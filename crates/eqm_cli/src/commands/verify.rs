//! Explicit bounded evidence runner execution and immutable result persistence.

use super::{CommandExecution, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{PreparedSession, SessionRequest, prepare};
use eqm_application::acquisition::{
    AcquisitionBackend, AcquisitionError, AcquisitionEvent, AcquisitionResultBudget,
    AcquisitionRunKey, AcquisitionTerminal, LocalPlanApproval, dispatch_acquisition,
    publish_acquisition_result, record_acquisition_event,
};
use eqm_application::acquisition_preview::{
    AcquisitionPreviewInput, MAX_PREVIEW_INVOCATIONS, preview_invocation,
};
use eqm_application::evaluation::local_acquisition_profiles;
use eqm_application::host_execution::{HostExecutionError, HostSecretProvider, LocalHostPolicy};
use eqm_application::source::{DevelopmentSource, inspect_development_source};
use eqm_domain::{
    AttemptAggregate, CampaignId, EvidenceKind, PlanId, RunId, Sha256Digest, TrustLevel, UtcInstant,
};
use eqm_manifest::confined::ConfinedFile;
use eqm_protocol::{
    AcquisitionPreviewDto, AttachmentDto, CommandIdentity, EvaluationModeDto, EvidencePayloadDto,
    EvidenceResultDto, EvidenceSelectorDto, FacetStatusDto, InvocationContextDto,
    PlanResolutionErrorDto, ProfileValueDto, ReportEnvelope, VerifyResultDto,
};
use eqm_runner::{
    CancellationToken, InvocationBindings, LocalExecutionContext, NormalizedTestResult,
    OutputRedaction, TestResultReadError,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

/// Executes selected executable evidence specifications or reports a dry-run plan.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    execute_cancellable(parsed, start, &CancellationToken::default())
}

/// Executes selected evidence under the CLI acquisition lifecycle.
pub fn execute_cancellable(
    parsed: ParsedCli,
    start: &Path,
    cancellation: &CancellationToken,
) -> Result<CommandExecution, Box<dyn Error>> {
    execute_authorized(parsed, start, None, None, None, cancellation)
}

#[cfg(test)]
fn execute_with_host(
    parsed: ParsedCli,
    start: &Path,
    host: Option<&LocalHostPolicy>,
    approval: Option<&LocalPlanApproval>,
    secret_provider: Option<&dyn HostSecretProvider>,
) -> Result<CommandExecution, Box<dyn Error>> {
    execute_authorized(
        parsed,
        start,
        host,
        approval,
        secret_provider,
        &CancellationToken::default(),
    )
}

fn execute_authorized(
    parsed: ParsedCli,
    start: &Path,
    host: Option<&LocalHostPolicy>,
    approval: Option<&LocalPlanApproval>,
    secret_provider: Option<&dyn HostSecretProvider>,
    cancellation: &CancellationToken,
) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let format = parsed.global.format;
    let profiles = parsed.global.profiles.clone();
    let scenarios = parsed.global.scenarios.clone();
    let policy = parsed.global.policy.clone();
    let unit = option(&parsed, "--unit").map(str::to_owned);
    let target = option(&parsed, "--target").map(str::to_owned);
    let dry_run = parsed.command.options.contains_key("--dry-run");
    let affected = parsed.command.options.contains_key("--affected");
    if dry_run && affected {
        return Err("verify --dry-run --affected requires non-executing affected selection".into());
    }
    if affected {
        return Err("verify --affected requires a resolved acquisition selection".into());
    }
    let request = SessionRequest::new(parsed.global, parsed.command.name);
    let session = prepare(&request, start)?;
    let graph = session.finalized().graph();
    if dry_run {
        if let Some(unit) = &unit
            && !graph.surfaces().keys().any(|id| id.as_str() == unit)
        {
            return Err("verify selected an unknown unit".into());
        }
        if let Some(target) = &target
            && !graph.targets().keys().any(|id| id.as_str() == target)
        {
            return Err("verify selected an unknown target".into());
        }
    }
    let (selection, obligations) =
        evaluation::derive_with_policy(&session, policy.as_deref(), &profiles, &scenarios)?;
    let selected_profiles = local_acquisition_profiles(&selection)?;
    let mut plan = Vec::new();
    for binding in graph.bindings().values().filter(|binding| {
        unit.as_deref()
            .is_none_or(|value| binding.unit().as_str() == value)
            && target
                .as_deref()
                .is_none_or(|value| binding.target().as_str() == value)
    }) {
        for specification in binding
            .evidence()
            .values()
            .filter(|specification| specification.runner().is_some())
        {
            if dry_run && plan.len() == MAX_PREVIEW_INVOCATIONS {
                return Err("acquisition preview exceeds the invocation limit".into());
            }
            plan.push((binding, specification));
        }
    }
    plan.sort_by_cached_key(|(binding, specification)| {
        format!("{}:{}", binding.id(), specification.id())
    });
    let scenarios: BTreeSet<_> = scenarios.into_iter().collect();
    let approval_workspace = session.approval_workspace_digest()?;
    let context_digest = Sha256Digest::hash_content(&serde_json::to_vec(&(
        "eqm:acquisition-context:v1",
        approval_workspace.to_string(),
        &selected_profiles,
        policy,
        scenarios,
        unit,
        target,
        offline,
    ))?);
    if dry_run {
        let preview = prepare_preview(&session, &plan, context_digest, offline)?;
        let exit_code = u8::from(!preview.unresolved.is_empty());
        let heading = if preview.invocations.is_empty() && preview.unresolved.is_empty() {
            "Verification dry run\nNo invocations selected\n".to_owned()
        } else {
            format!(
                "Verification dry run\nResolved invocations {}\nUnresolved invocations {}\n",
                preview.invocations.len(),
                preview.unresolved.len()
            )
        };
        let result = VerifyResultDto {
            kind: CommandIdentity::Verify,
            selection: plan
                .iter()
                .map(|(binding, specification)| format!("{}:{}", binding.id(), specification.id()))
                .collect::<BTreeSet<_>>(),
            evidence_results: BTreeSet::<String>::new(),
            summary: BTreeMap::new(),
            plan: Some(preview),
        };
        let mut report = render(
            &session,
            offline,
            result,
            exit_code,
            evaluation::scope_diagnostics(&obligations)?,
        )?;
        report.payload.human = crate::renderer::bounded_human_json(
            &report.payload.json,
            &heading,
            format,
            eqm_protocol::MAX_REPORT_JSON_BYTES,
        )?;
        return Ok(report);
    }
    if plan.is_empty() || cancellation.is_cancelled() {
        return render(
            &session,
            offline,
            VerifyResultDto {
                kind: CommandIdentity::Verify,
                selection: BTreeSet::<String>::new(),
                evidence_results: BTreeSet::<String>::new(),
                summary: BTreeMap::new(),
                plan: None,
            },
            if cancellation.is_cancelled() {
                super::ACQUISITION_CANCELLED_EXIT
            } else {
                0
            },
            evaluation::scope_diagnostics(&obligations)?,
        );
    }
    let host = host.ok_or(HostExecutionError::MissingAuthority)?;
    if offline {
        return Err("offline runner execution requires a network-enforced backend".into());
    }
    let candidate = prepare_preview(&session, &plan, context_digest, offline)?;
    let mut admitted = Vec::with_capacity(plan.len());
    for &(binding, specification) in &plan {
        let definition = selected_runner(&session, specification)?;
        let target_authority = session
            .finalized()
            .graph()
            .targets()
            .get(binding.target())
            .ok_or("binding target")?;
        let (resolved, _) = host.resolve(
            session.repository_root(),
            target_authority.root(),
            definition,
        )?;
        let eqm_runner::ResolvedProgram::Repository { digest, .. } = resolved.program() else {
            return Err(AcquisitionError::Unauthorized.into());
        };
        admitted.push((
            binding,
            specification,
            definition,
            target_authority.root(),
            *digest,
            resolved,
        ));
    }
    let approval = approval.ok_or(AcquisitionError::Unauthorized)?;
    approval.verify(host, &candidate)?;
    let reviewed = candidate
        .invocations
        .iter()
        .map(|invocation| (invocation.selection.as_str(), invocation))
        .collect::<BTreeMap<_, _>>();
    for (binding, specification, _, _, digest, _) in &admitted {
        let selection = format!("{}:{}", binding.id(), specification.id());
        if !reviewed
            .get(selection.as_str())
            .is_some_and(|invocation| invocation.executable_digest == digest.to_string())
        {
            return Err(AcquisitionError::Unauthorized.into());
        }
    }
    let batch_secrets = admitted
        .iter()
        .take_while(|_| !cancellation.is_cancelled())
        .map(|(_, _, _, _, _, runner)| host.resolve_secrets(runner, secret_provider))
        .collect::<Result<Vec<_>, _>>()?;
    let plan_digest = approval.plan_digest();
    let plan_id = PlanId::new(format!("local.{}", digest_id_segments(plan_digest)))?;
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random).map_err(|_| "cannot allocate acquisition campaign identity")?;
    let campaign = CampaignId::new(format!(
        "local.{}",
        digest_id_segments(Sha256Digest::hash_content(&random))
    ))?;
    let invocations = reviewed
        .keys()
        .map(|&selection| {
            let run = RunId::new(format!(
                "invocation.{}",
                digest_id_segments(Sha256Digest::hash_content(selection.as_bytes()))
            ))?;
            Ok::<_, eqm_domain::IdParseError>((selection, run))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let journal = |run: &RunId, event| {
        record_acquisition_event(
            session.repository_root(),
            &AcquisitionRunKey {
                plan: &plan_id,
                plan_digest,
                campaign: &campaign,
                run,
            },
            event,
        )
    };
    let mut registered = Vec::new();
    for (&selection, run) in &invocations {
        let invocation = reviewed
            .get(selection)
            .ok_or(AcquisitionError::Unauthorized)?;
        let start = AcquisitionEvent::Started {
            selection,
            expected_cases: &invocation.expected_cases,
        };
        if let Err(error) = journal(run, start) {
            for run in registered {
                journal(
                    run,
                    AcquisitionEvent::Terminal(AcquisitionTerminal::Skipped),
                )?;
            }
            return Err(error);
        }
        registered.push(run);
    }
    let mut results = BTreeSet::new();
    let mut summary = BTreeMap::new();
    let mut failed = false;
    let mut trust_failed = false;
    let mut entered = BTreeSet::new();
    let mut result_budget = AcquisitionResultBudget::default();
    let batch_result = (|| -> Result<(), Box<dyn Error>> {
        for ((binding, specification, definition, target, approved_program, _), secrets) in
            admitted.into_iter().zip(batch_secrets)
        {
            if cancellation.is_cancelled() {
                break;
            }
            // Earlier processes may have changed later runner inputs or the workspace.
            let (resolved, target_root) =
                host.resolve(session.repository_root(), target, definition)?;
            let current = prepare(&request, start)?;
            if current.approval_workspace_digest()? != approval_workspace
                || current.repository_root() != session.repository_root()
            {
                return Err(AcquisitionError::Unauthorized.into());
            }
            let selection = format!("{}:{}", binding.id(), specification.id());
            let approved = reviewed
                .get(selection.as_str())
                .ok_or(AcquisitionError::Unauthorized)?;
            let fresh = prepare_preview(
                &current,
                &[(binding, specification)],
                context_digest,
                offline,
            )?;
            if fresh.invocations.len() != 1 || fresh.invocations.first() != Some(*approved) {
                return Err(AcquisitionError::Unauthorized.into());
            }
            if !matches!(resolved.program(), eqm_runner::ResolvedProgram::Repository { digest, .. }
            if *digest == approved_program)
            {
                return Err(AcquisitionError::Unauthorized.into());
            }
            let runner_id = resolved.definition().id();
            let run = invocations
                .get(selection.as_str())
                .ok_or(AcquisitionError::Unauthorized)?;
            entered.insert(run);
            let key = AcquisitionRunKey {
                plan: &plan_id,
                plan_digest,
                campaign: &campaign,
                run,
            };
            let mut terminal = AcquisitionTerminal::Failed;
            let publication = (|| -> Result<_, Box<dyn Error>> {
                let before = inspect_development_source(&host.workspace, &host.development_git)?;
                if cancellation.is_cancelled() {
                    terminal = AcquisitionTerminal::Cancelled;
                    return Ok(None);
                }
                let mut result_file =
                    stage_result(&host.workspace, &approved.result_path, !secrets.is_empty())?;
                let selector = specification.selector().ok_or("executable selector")?;
                let selector_json = serde_json::to_string(&EvidenceSelectorDto::from(selector))?;
                let bindings =
                    InvocationBindings::new(target_root, &selector_json, result_file.path())?;
                let context = LocalExecutionContext {
                    workspace_root: session.repository_root().to_path_buf(),
                    trusted_path: host.trusted_path.clone().unwrap_or_default(),
                    secrets,
                    cancellation: cancellation.clone(),
                };
                let redaction = OutputRedaction::new(&context.secrets);
                let normalized = (|| -> Result<_, Box<dyn Error>> {
                    let report = dispatch_acquisition(
                        &resolved,
                        &bindings,
                        AcquisitionBackend::Local {
                            context: &context,
                            locked_program: None,
                        },
                    )?;
                    match report.outcome {
                        eqm_runner::ExecutionOutcome::Succeeded => {}
                        eqm_runner::ExecutionOutcome::Cancelled => {
                            terminal = AcquisitionTerminal::Cancelled;
                            return Ok(None);
                        }
                        outcome => {
                            terminal = match outcome {
                                eqm_runner::ExecutionOutcome::TimedOut => {
                                    AcquisitionTerminal::TimedOut
                                }
                                eqm_runner::ExecutionOutcome::OutputLimitExceeded => {
                                    AcquisitionTerminal::OutputLimitExceeded
                                }
                                _ => AcquisitionTerminal::Failed,
                            };
                            return Err(
                                format!("runner `{runner_id}` failed with {outcome:?}").into()
                            );
                        }
                    }
                    if cancellation.is_cancelled() {
                        terminal = AcquisitionTerminal::Cancelled;
                        return Ok(None);
                    }
                    let captured = result_file.read(selector, &mut result_budget);
                    if cancellation.is_cancelled() {
                        terminal = AcquisitionTerminal::Cancelled;
                        return Ok(None);
                    }
                    if let Err(error) = &captured {
                        terminal = if matches!(
                            error.downcast_ref::<TestResultReadError>(),
                            Some(
                                TestResultReadError::TooLarge
                                    | TestResultReadError::AttachmentLimit
                            )
                        ) {
                            AcquisitionTerminal::OutputLimitExceeded
                        } else {
                            AcquisitionTerminal::InvalidResult
                        };
                    }
                    captured
                        .map(Some)
                        .map_err(|error| redaction.result_error(error))
                })();
                result_file.clear_sensitive_contents()?;
                let Some(normalized) = normalized? else {
                    return Ok(None);
                };
                if cancellation.is_cancelled() {
                    terminal = AcquisitionTerminal::Cancelled;
                    return Ok(None);
                }
                let provenance = before.confirm(&inspect_development_source(
                    &host.workspace,
                    &host.development_git,
                )?)?;
                let minimum = specification
                    .minimum_count()
                    .unwrap_or(eqm_domain::PositiveCount::ONE);
                let insufficient_trust = obligations.obligations.values().any(|obligation| {
                    obligation.key.unit == *binding.unit()
                        && specification
                            .requirements()
                            .contains(&obligation.key.requirement)
                        && specification.facets().contains(&obligation.key.facet)
                        && matches!(
                            &obligation.key.subject,
                            eqm_engine::ScopeSubject::Target(target) if target == binding.target()
                        )
                        && obligation.strength.minimum_trust > TrustLevel::UntrustedLocal
                });
                let status = if insufficient_trust {
                    FacetStatusDto::Unknown
                } else {
                    match normalized.execution().aggregate(minimum) {
                        AttemptAggregate::Satisfied => FacetStatusDto::Satisfied,
                        AttemptAggregate::Failed => FacetStatusDto::Failed,
                        AttemptAggregate::Unstable => FacetStatusDto::Unstable,
                        AttemptAggregate::Missing => FacetStatusDto::Missing,
                        AttemptAggregate::Unknown => FacetStatusDto::Unknown,
                    }
                };
                let evidence = evidence_value(
                    &session,
                    binding,
                    specification,
                    resolved.digest(),
                    &selected_profiles,
                    &normalized,
                    &provenance,
                )?;
                redaction.check_evidence(&evidence["payload"], &evidence["attachments"])?;
                let bytes = serde_json::to_vec(&evidence)?;
                let digest = evidence["result_digest"]
                    .as_str()
                    .ok_or("validated evidence digest is missing")?
                    .parse()?;
                record_acquisition_event(
                    session.repository_root(),
                    &key,
                    AcquisitionEvent::Publication(digest),
                )?;
                let Some(outcome) =
                    publish_acquisition_result(session.repository_root(), &bytes, cancellation)?
                else {
                    terminal = AcquisitionTerminal::Cancelled;
                    return Ok(None);
                };
                terminal = AcquisitionTerminal::Published(outcome.digest);
                Ok(Some((outcome, status, insufficient_trust)))
            })();
            record_acquisition_event(
                session.repository_root(),
                &key,
                AcquisitionEvent::Terminal(terminal),
            )?;
            let Some((outcome, status, insufficient_trust)) = publication? else {
                break;
            };
            results.insert(outcome.digest.to_string());
            trust_failed |= insufficient_trust;
            failed |= status != FacetStatusDto::Satisfied;
            *summary.entry(status).or_insert(0) += 1;
        }
        Ok(())
    })();
    let not_run = if cancellation.is_cancelled() {
        AcquisitionTerminal::Cancelled
    } else {
        AcquisitionTerminal::Skipped
    };
    for run in invocations.values().filter(|run| !entered.contains(*run)) {
        journal(run, AcquisitionEvent::Terminal(not_run))?;
    }
    batch_result?;
    let result = VerifyResultDto {
        kind: CommandIdentity::Verify,
        selection: BTreeSet::from_iter(results.iter().map(|digest| format!("evidence:{digest}"))),
        evidence_results: results,
        summary,
        plan: None,
    };
    render(
        &session,
        offline,
        result,
        if cancellation.is_cancelled() {
            super::ACQUISITION_CANCELLED_EXIT
        } else if trust_failed {
            7
        } else if failed {
            1
        } else {
            0
        },
        evaluation::scope_diagnostics(&obligations)?,
    )
}

fn digest_id_segments(digest: Sha256Digest) -> String {
    let rendered = digest.to_string();
    let (first, second) = rendered.trim_start_matches("sha256:").split_at(32);
    format!("d{first}.d{second}")
}

fn selected_runner<'a>(
    session: &'a PreparedSession,
    specification: &eqm_domain::EvidenceSpecification,
) -> Result<&'a eqm_domain::RunnerDefinition, Box<dyn Error>> {
    let id = specification.runner().ok_or("selection has no runner")?;
    let mut definitions = session
        .finalized()
        .graph()
        .runners()
        .values()
        .filter(|definition| definition.id() == id);
    let definition = definitions
        .next()
        .ok_or_else(|| format!("runner `{id}` is unavailable"))?;
    if definitions.next().is_some() {
        return Err(format!("runner `{id}` did not resolve uniquely").into());
    }
    Ok(definition)
}

fn prepare_preview(
    session: &PreparedSession,
    selected: &[(&eqm_domain::Binding, &eqm_domain::EvidenceSpecification)],
    context: Sha256Digest,
    offline: bool,
) -> Result<AcquisitionPreviewDto, Box<dyn Error>> {
    if selected.len() > MAX_PREVIEW_INVOCATIONS {
        return Err("acquisition preview exceeds the invocation limit".into());
    }
    let mut invocations = Vec::new();
    let mut unresolved = Vec::new();
    let mut remaining_bytes = 4 * eqm_domain::MAX_RAW_EVIDENCE_BYTES;
    let mut remaining_payload = eqm_domain::MAX_RAW_EVIDENCE_BYTES;
    for (binding, specification) in selected {
        let resolved = (|| -> Result<_, Box<dyn Error>> {
            let runner = selected_runner(session, specification)?;
            let target = session
                .finalized()
                .graph()
                .targets()
                .get(binding.target())
                .ok_or("target is unavailable")?;
            let selector = specification
                .selector()
                .ok_or("evidence selector is unavailable")?;
            Ok(preview_invocation(
                &AcquisitionPreviewInput {
                    workspace: session.repository_root(),
                    binding: binding.id(),
                    specification: specification.id(),
                    target: binding.target(),
                    target_root: target.root(),
                    selector,
                    runner,
                    offline,
                },
                &mut remaining_bytes,
            )?)
        })();
        match resolved {
            Ok(invocation) => {
                charge_preview_bytes(&mut remaining_payload, &invocation)?;
                invocations.push(invocation);
            }
            Err(error) => {
                let failure = PlanResolutionErrorDto {
                    selection: format!("{}:{}", binding.id(), specification.id()),
                    reason: error.to_string(),
                };
                charge_preview_bytes(&mut remaining_payload, &failure)?;
                unresolved.push(failure);
            }
        }
    }
    Ok(AcquisitionPreviewDto::new(
        session.workspace_digest(),
        context,
        invocations,
        unresolved,
    )?)
}

fn charge_preview_bytes(
    remaining: &mut usize,
    record: &impl serde::Serialize,
) -> Result<(), eqm_protocol::BoundedJsonError> {
    let available = remaining
        .checked_sub(1)
        .ok_or(eqm_protocol::BoundedJsonError::LimitExceeded)?;
    let size = eqm_protocol::to_bounded_json(record, available)?.len();
    *remaining = available - size;
    Ok(())
}

fn evidence_value(
    session: &PreparedSession,
    binding: &eqm_domain::Binding,
    specification: &eqm_domain::EvidenceSpecification,
    runner_digest: Sha256Digest,
    profiles: &[ProfileValueDto],
    normalized: &eqm_runner::NormalizedTestResult,
    provenance: &DevelopmentSource,
) -> Result<Value, Box<dyn Error>> {
    let repository = provenance.repository().as_str().to_owned();
    let source_commit = provenance.source_commit().as_str().to_owned();
    let coordinate = format!("{}:{}", binding.id(), specification.id());
    let coordinate_digest = Sha256Digest::hash_content(coordinate.as_bytes());
    let payload = match specification.kind() {
        EvidenceKind::StructuralCheck => EvidencePayloadDto::StructuralCheck {
            execution: normalized.execution().into(),
        },
        EvidenceKind::Test => EvidencePayloadDto::Test {
            execution: normalized.execution().into(),
        },
        EvidenceKind::Snapshot => EvidencePayloadDto::Snapshot {
            execution: normalized.execution().into(),
        },
        _ => return Err("non-executable evidence reached runner execution".into()),
    };
    let mut value = serde_json::to_value(EvidenceResultDto {
        schema: eqm_protocol::EVIDENCE_RESULT_SCHEMA.to_string(),
        id: String::new(),
        subject: eqm_protocol::EvidenceSubjectDto {
            repository: repository.clone(),
            repository_id_digest: Sha256Digest::hash_content(repository.as_bytes()).to_string(),
            scope: eqm_protocol::ScopeSubjectDto::Target {
                target: binding.target().as_str().to_owned(),
            },
            source_commit,
            build_id: None,
            artifact_digest: None,
            target_configuration_digest: session.workspace_digest().to_string(),
        },
        target: binding.target().as_str().to_owned(),
        unit: binding.unit().as_str().to_owned(),
        requirements: specification
            .requirements()
            .iter()
            .map(ToString::to_string)
            .collect(),
        facets: specification
            .facets()
            .iter()
            .map(ToString::to_string)
            .collect(),
        kind: specification.kind().to_string(),
        evidence_spec_digest: coordinate_digest.to_string(),
        contract_digest: session.workspace_digest().to_string(),
        binding_digest: coordinate_digest.to_string(),
        policy_digest: session.workspace_digest().to_string(),
        runner_digest: Some(runner_digest.to_string()),
        adapter_digest: None,
        runtime_facts_digest: None,
        release_record_digest: None,
        profile_values: profiles.to_vec(),
        producer: if provenance.untracked_inputs() {
            "producer://local/eqm/v1-development-dirty"
        } else {
            "producer://local/eqm/v1-development-unverified"
        }
        .to_owned(),
        claimed_trust: "untrusted_local".to_owned(),
        observed_at: evaluated_at()?.to_string(),
        payload,
        attachments: normalized
            .attachments()
            .values()
            .map(AttachmentDto::from)
            .collect(),
        result_digest: String::new(),
    })?;
    {
        let object = value.as_object_mut().ok_or("evidence object")?;
        object.remove("id");
        object.remove("result_digest");
    }
    let digest = Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&value)?).to_string();
    let object = value.as_object_mut().ok_or("evidence object")?;
    object.insert("id".to_owned(), Value::String(digest.clone()));
    object.insert("result_digest".to_owned(), Value::String(digest));
    Ok(value)
}

struct StagedResult<'a> {
    root: &'a Path,
    relative: eqm_domain::RepoPath,
    owned: fs::File,
    sensitive: bool,
}

impl StagedResult<'_> {
    fn path(&self) -> PathBuf {
        self.root.join(self.relative.as_str())
    }

    fn clear_sensitive_contents(&mut self) -> std::io::Result<()> {
        if self.sensitive {
            // Only discard contents of the fresh inode EQM created for this
            // invocation. A substituted result at the name is foreign.
            self.owned.set_len(0)?;
            self.sensitive = false;
        }
        Ok(())
    }

    fn read(
        &self,
        expected: &eqm_domain::EvidenceSelector,
        budget: &mut AcquisitionResultBudget,
    ) -> Result<NormalizedTestResult, Box<dyn Error>> {
        let result = ConfinedFile::open(self.root, Path::new(self.relative.as_str()))?;
        result.require_same_file(&self.owned)?;
        budget.read(result, expected)
    }
}

impl Drop for StagedResult<'_> {
    fn drop(&mut self) {
        if self.clear_sensitive_contents().is_err() {
            return;
        }
        // A worker-controlled replacement does not belong to this staging handle.
        if let Ok(file) = ConfinedFile::open(self.root, Path::new(self.relative.as_str())) {
            let _ = file.retire_owned(&self.owned);
        }
    }
}

fn stage_result<'a>(
    root: &'a Path,
    approved_path: &str,
    sensitive: bool,
) -> Result<StagedResult<'a>, Box<dyn Error>> {
    let coordinate = eqm_domain::RepoPath::new(approved_path)?;
    let relative = Path::new(coordinate.as_str());
    let parent = relative
        .parent()
        .ok_or("approved result has no directory")?;
    if !parent.starts_with(".eqm/work") {
        return Err(AcquisitionError::Unauthorized.into());
    }
    let mut directory = root.to_path_buf();
    for component in parent.components() {
        directory.push(component.as_os_str());
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        if !fs::symlink_metadata(&directory)?.is_dir() {
            return Err("unsafe generated work directory".into());
        }
    }
    let path = root.join(relative);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let owned = options.open(&path)?;
    let result = StagedResult {
        root,
        relative: coordinate,
        owned,
        sensitive,
    };
    ConfinedFile::open(root, Path::new(result.relative.as_str()))?
        .require_same_file(&result.owned)?;
    Ok(result)
}

fn render(
    session: &PreparedSession,
    offline: bool,
    result: VerifyResultDto<BTreeSet<String>, BTreeSet<String>>,
    exit_code: u8,
    mut scope_diagnostics: Vec<eqm_domain::Diagnostic>,
) -> Result<CommandExecution, Box<dyn Error>> {
    let mut human = match exit_code {
        0 => "verification completed",
        super::ACQUISITION_CANCELLED_EXIT => "verification cancelled",
        _ => "verification found blocking evidence",
    }
    .to_owned();
    if exit_code == super::ACQUISITION_CANCELLED_EXIT {
        scope_diagnostics.push(super::acquisition_cancelled()?);
        if !result.evidence_results.is_empty() {
            human.push_str("\nCommitted evidence");
            for digest in &result.evidence_results {
                human.push('\n');
                human.push_str(digest);
            }
        }
    }
    let envelope = ReportEnvelope::new(
        CommandIdentity::Verify,
        Some(session.workspace_digest()),
        context(offline)?,
        Some(result),
        scope_diagnostics
            .iter()
            .map(eqm_protocol::DiagnosticDto::from_domain)
            .collect(),
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human,
            json: serde_json::from_slice(&envelope.to_json()?)?,
            sarif: None,
            markdown: None,
        },
        exit_code,
    })
}

fn option<'a>(parsed: &'a ParsedCli, name: &str) -> Option<&'a str> {
    parsed
        .command
        .options
        .get(name)
        .and_then(|values| values.first())
        .and_then(Option::as_deref)
}

fn evaluated_at() -> Result<UtcInstant, Box<dyn Error>> {
    Ok(eqm_application::host_evaluation_second()?)
}

fn context(offline: bool) -> Result<InvocationContextDto<(), ()>, Box<dyn Error>> {
    Ok(InvocationContextDto::new(
        EvaluationModeDto::Development,
        Vec::new(),
        None,
        None,
        offline,
        evaluated_at()?,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ParseOutcome, parse};
    use eqm_manifest::confined::ConfinedReadError;
    use eqm_runner::MAX_RESULT_BYTES;
    use std::process::Command;

    #[test]
    fn dry_run_returns_an_exact_plan_without_execution_or_writes() -> Result<(), Box<dyn Error>> {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        for path in ["apps/android/gradlew", "apps/ios/bin/run-xctest"] {
            let executable = root.join(path);
            fs::create_dir_all(executable.parent().ok_or("fixture program parent")?)?;
            fs::write(
                &executable,
                b"#!/bin/sh\n/usr/bin/touch launched\nexit 99\n",
            )?;
            #[cfg(unix)]
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        }
        let args = ["verify", "--dry-run", "--format", "json", "--no-progress"];
        let ParseOutcome::Run(parsed) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let execution = execute(parsed, root)?;
        assert_eq!(execution.exit_code, 0);
        assert!(
            !execution.payload.json["result"]["selection"]
                .as_array()
                .ok_or("selection")?
                .is_empty()
        );
        let plan = &execution.payload.json["result"]["plan"];
        let tasks = plan["invocations"].as_array().ok_or("invocations")?;
        assert_eq!(tasks.len(), 2);
        let android = &tasks[0];
        assert_eq!(android["executable"], "apps/android/gradlew");
        assert_eq!(android["cwd"], "apps/android");
        assert_eq!(android["argv"][2]["kind"], "selector");
        assert_eq!(
            android["expected_cases"][0],
            "signupIdentifierDefaultsToEmail"
        );
        assert_eq!(android["environment"]["PATH"]["kind"], "trusted_path");
        assert_eq!(android["ambient_access_requires_approval"], true);
        assert_eq!(android["enforced_guarantees"], serde_json::json!([]));
        assert_eq!(android["timeout_ms"], 60000);
        assert!(
            android["result_path"]
                .as_str()
                .is_some_and(|path| path.ends_with("/result.json"))
        );
        assert!(plan["plan_digest"].as_str().is_some());
        let ParseOutcome::Run(human) = parse(["verify", "--dry-run", "--no-progress"])? else {
            return Err("human dry-run fixture request".into());
        };
        let human = execute(human, root)?.payload.human;
        let human_json = human
            .strip_prefix(
                "Verification dry run\nResolved invocations 2\nUnresolved invocations 0\n",
            )
            .ok_or("human preview heading")?;
        let human: serde_json::Value = serde_json::from_str(human_json)?;
        assert_eq!(human["result"], execution.payload.json["result"]);
        assert_eq!(human["diagnostics"], execution.payload.json["diagnostics"]);
        assert!(!root.join(".eqm").exists());
        assert!(!root.join("apps/android/launched").exists());

        #[cfg(unix)]
        {
            let foreign = tempfile::tempdir()?;
            std::os::unix::fs::symlink(foreign.path(), root.join(".eqm"))?;
            let ParseOutcome::Run(aliased) = parse(args)? else {
                return Err("unexpected help".into());
            };
            let aliased = execute(aliased, root)?;
            assert_eq!(aliased.exit_code, 1);
            assert_eq!(
                aliased.payload.json["result"]["plan"]["unresolved"][0]["reason"],
                "result destination is occupied or outside its workspace path"
            );
            assert!(fs::read_dir(foreign.path())?.next().is_none());
            fs::remove_file(root.join(".eqm"))?;
        }

        let ParseOutcome::Run(offline) = parse(["--offline", "verify", "--dry-run"])? else {
            return Err("unexpected help".into());
        };
        let offline = execute(offline, root)?;
        assert_eq!(offline.exit_code, 1);
        assert_eq!(
            offline.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "backend cannot enforce the requested host capabilities"
        );

        let ParseOutcome::Run(same) = parse(args)? else {
            return Err("unexpected help".into());
        };
        assert_eq!(*plan, execute(same, root)?.payload.json["result"]["plan"]);
        fs::write(root.join("apps/android/gradlew"), b"#!/bin/sh\nexit 88\n")?;
        let ParseOutcome::Run(changed) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let changed = execute(changed, root)?.payload.json;
        assert_ne!(
            plan["plan_digest"],
            changed["result"]["plan"]["plan_digest"]
        );
        fs::remove_file(root.join("apps/ios/bin/run-xctest"))?;
        let ParseOutcome::Run(missing) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let missing = execute(missing, root)?;
        assert_eq!(missing.exit_code, 1);
        assert!(missing.payload.json["result"]["plan"]["plan_digest"].is_null());
        assert_eq!(
            missing.payload.json["result"]["plan"]["unresolved"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        let file = fs::OpenOptions::new()
            .write(true)
            .open(root.join("apps/android/gradlew"))?;
        file.set_len(eqm_domain::MAX_RAW_EVIDENCE_BYTES as u64 + 1)?;
        drop(file);
        let ParseOutcome::Run(oversized) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let oversized = execute(oversized, root)?;
        assert_eq!(oversized.exit_code, 1);
        assert_eq!(
            oversized.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "executable exceeds the remaining preview byte limit"
        );
        assert!(!root.join(".eqm").exists());
        Ok(())
    }

    #[test]
    fn dry_run_distinguishes_empty_selections_and_refuses_commit_materialization()
    -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        for (option, message) in [
            ("--target", "verify selected an unknown target"),
            ("--unit", "verify selected an unknown unit"),
        ] {
            let ParseOutcome::Run(unknown) = parse([
                "--policy",
                "policy.unknown",
                "verify",
                "--dry-run",
                option,
                "unknown",
            ])?
            else {
                return Err("unexpected help".into());
            };
            assert_eq!(
                execute(unknown, repository.path())
                    .err()
                    .map(|error| error.to_string()),
                Some(message.to_owned())
            );
        }
        let ParseOutcome::Run(empty) =
            parse(["verify", "--dry-run", "--unit", "account.create.signup.otp"])?
        else {
            return Err("unexpected help".into());
        };
        let empty = execute(empty, repository.path())?;
        assert_eq!(empty.exit_code, 0);
        assert_eq!(
            empty.payload.json["result"]["plan"]["invocations"],
            serde_json::json!([])
        );
        assert!(empty.payload.json["result"]["plan"]["plan_digest"].is_string());
        assert!(
            empty
                .payload
                .human
                .starts_with("Verification dry run\nNo invocations selected\n")
        );

        let ParseOutcome::Run(affected) = parse([
            "--baseline",
            "0123456789abcdef0123456789abcdef01234567",
            "verify",
            "--dry-run",
            "--affected",
        ])?
        else {
            return Err("unexpected help".into());
        };
        assert_eq!(
            execute(affected, &repository.path().join("unavailable"))
                .err()
                .map(|error| error.to_string()),
            Some(
                "verify --dry-run --affected requires non-executing affected selection".to_owned()
            )
        );
        assert!(!repository.path().join(".eqm").exists());
        Ok(())
    }

    #[test]
    fn preview_budget_counts_unresolved_rows_and_their_framing() -> Result<(), Box<dyn Error>> {
        let failure = PlanResolutionErrorDto {
            selection: "binding.fixture:case".to_owned(),
            reason: "fixture program is unavailable".to_owned(),
        };
        let needed = serde_json::to_vec(&failure)?.len() + 1;
        let mut remaining = needed;
        charge_preview_bytes(&mut remaining, &failure)?;
        assert_eq!(remaining, 0);
        assert!(matches!(
            charge_preview_bytes(&mut remaining, &failure),
            Err(eqm_protocol::BoundedJsonError::LimitExceeded)
        ));
        let mut insufficient = needed - 1;
        assert!(matches!(
            charge_preview_bytes(&mut insufficient, &failure),
            Err(eqm_protocol::BoundedJsonError::LimitExceeded)
        ));
        assert_eq!(insufficient, needed - 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn dry_run_requires_a_usable_native_environment_and_working_directory()
    -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let runner_path = root.join("eqm/runners/runner.android.toml");
        let runner = fs::read_to_string(&runner_path)?;
        let executable = root.join("apps/android/gradlew");
        fs::create_dir_all(executable.parent().ok_or("fixture program parent")?)?;
        fs::write(&executable, b"#!/bin/sh\nexit 82\n")?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        let destination = ".eqm/work/binding.android.auth_signup/identifier_behavior";
        let args = ["verify", "--dry-run", "--target", "android"];
        let run = |manifest: String| -> Result<_, Box<dyn Error>> {
            fs::write(&runner_path, manifest)?;
            let ParseOutcome::Run(parsed) = parse(args)? else {
                return Err("unexpected help".into());
            };
            execute(parsed, root)
        };
        let repository_cwd = run(runner.replace("{target_root}", destination))?;
        assert_eq!(repository_cwd.exit_code, 1);
        assert_eq!(
            repository_cwd.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "working directory is unavailable or outside its workspace path"
        );
        let metadata_cwd = run(runner.replace("{target_root}", ".git"))?;
        assert_eq!(metadata_cwd.exit_code, 1);
        assert!(metadata_cwd.payload.json["result"]["plan"]["plan_digest"].is_null());
        assert_eq!(
            metadata_cwd.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "working directory is unavailable or outside its workspace path"
        );
        let result_cwd = run(runner.replace("{target_root}", "{result_path}"))?;
        assert_eq!(result_cwd.exit_code, 0);
        assert_eq!(
            result_cwd.payload.json["result"]["plan"]["invocations"][0]["cwd"],
            destination
        );

        let duplicate_selector = run(runner.replace(
            "\"{selector_json}\"",
            "\"{selector_json}\", \"{selector_json}\"",
        ))?;
        assert_eq!(duplicate_selector.exit_code, 1);
        let unresolved = &duplicate_selector.payload.json["result"]["plan"];
        assert_eq!(unresolved["invocations"], serde_json::json!([]));
        assert!(unresolved["plan_digest"].is_null());
        assert_eq!(
            unresolved["unresolved"][0]["reason"],
            "selector or typed arguments cannot be resolved"
        );
        assert!(!root.join(".eqm").exists());

        let container = run(runner.replace("backend = \"local\"", "backend = \"container\""))?;
        assert_eq!(container.exit_code, 1);
        assert!(container.payload.json["result"]["plan"]["plan_digest"].is_null());
        assert_eq!(
            container.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "backend cannot enforce the requested host capabilities"
        );

        let literal = run(runner.replace(
            "source = \"trusted_path\"",
            "source = \"literal\"\nvalue = \"/bin\"",
        ))?;
        assert_eq!(literal.exit_code, 1);
        assert!(literal.payload.json["result"]["plan"]["plan_digest"].is_null());
        assert_eq!(
            literal.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "environment source is unavailable for the native backend"
        );
        assert!(!root.join(".eqm").exists());
        Ok(())
    }

    #[cfg(unix)]
    fn fixture_host(
        root: &Path,
        target: &str,
        runner: &str,
        program: &str,
        approved_bytes: &[u8],
    ) -> Result<LocalHostPolicy, Box<dyn Error>> {
        use eqm_domain::{
            DurationMillis, EnvironmentName, PositiveCount, RepoPath, Revision, RunnerBackend,
            RunnerId,
        };
        let id = RunnerId::new(runner)?;
        let authority = eqm_runner::RunnerResolutionAuthority {
            id: id.clone(),
            revision: Revision::new(1)?,
            backends: BTreeSet::from([RunnerBackend::Local]),
            repository_programs: BTreeMap::from([(
                RepoPath::new(program)?,
                Sha256Digest::hash_content(approved_bytes),
            )]),
            backend_guarantees: BTreeMap::new(),
            maximum_timeout: DurationMillis::new(60_000)?,
            maximum_output_bytes: PositiveCount::new(1_048_576)?,
            maximum_concurrency: PositiveCount::ONE,
        };
        Ok(LocalHostPolicy {
            protection: eqm_application::host_execution::WorkerProtection::Development,
            development_git: PathBuf::from("/usr/bin/git").canonicalize()?,
            workspace: root.canonicalize()?,
            targets: BTreeSet::from([RepoPath::new(target)?]),
            runners: BTreeMap::from([(id, authority)]),
            environment: BTreeSet::from([EnvironmentName::new("PATH")?]),
            secret_references: BTreeMap::new(),
            trusted_path: Some("/usr/bin:/bin".into()),
            allow_ambient_user_access: true,
            allow_ambient_network: true,
        })
    }

    #[cfg(unix)]
    fn fixture_approval<'a>(
        args: impl IntoIterator<Item = &'a str>,
        root: &Path,
        host: &LocalHostPolicy,
    ) -> Result<LocalPlanApproval, Box<dyn Error>> {
        let ParseOutcome::Run(parsed) = parse(args.into_iter().chain(["--dry-run"]))? else {
            return Err("unexpected help".into());
        };
        let preview = execute(parsed, root)?;
        let digest = preview.payload.json["result"]["plan"]["plan_digest"]
            .as_str()
            .ok_or("fixture preview is unresolved")?
            .parse()?;
        Ok(LocalPlanApproval::new(
            eqm_application::acquisition::AcquisitionRequest::new(digest),
            host,
        ))
    }

    #[cfg(unix)]
    #[test]
    fn reviewed_host_environment_and_secrets_are_explicit() -> Result<(), Box<dyn Error>> {
        use eqm_domain::{EnvironmentName, RunnerId, SecretProviderRef};
        use std::cell::Cell;
        use std::os::unix::fs::PermissionsExt as _;

        const AMBIENT: &str = "EQM_S103_AMBIENT_MARKER";
        const CREDENTIAL: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        if std::env::var_os(AMBIENT).is_none() {
            let module = module_path!().split_once("::").ok_or("test module")?.1;
            let test = format!("{module}::reviewed_host_environment_and_secrets_are_explicit");
            let child = Command::new(std::env::current_exe()?)
                .args(["--exact", &test])
                .env(AMBIENT, "present-in-parent")
                .env("EQM_S103_TOKEN", "ambient-token")
                .output()?;
            assert!(
                child.status.success(),
                "{}",
                String::from_utf8_lossy(&child.stdout)
            );
            assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
            return Ok(());
        }

        struct FixtureProvider {
            reference: SecretProviderRef,
            calls: Cell<usize>,
            value: Option<&'static str>,
        }
        impl HostSecretProvider for FixtureProvider {
            fn resolve(&self, reference: &SecretProviderRef) -> Option<Box<str>> {
                assert_eq!(reference, &self.reference);
                self.calls.set(self.calls.get() + 1);
                self.value.map(Box::from)
            }
        }

        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let runner_path = root.join("eqm/runners/runner.android.toml");
        let base = fs::read_to_string(&runner_path)?;
        let reference = SecretProviderRef::new("secret://fixture/eqm_token")?;
        let path = "/eqm-fixture/native-tools:/usr/bin";
        let configuration = format!(
            r#"{base}
[[environment]]
name = "TZ"
source = "utc_timezone"

[[secrets]]
name = "EQM_S103_TOKEN"
provider = "{reference}"
"#,
            reference = reference.as_str()
        );
        fs::write(&runner_path, &configuration)?;
        let program = "apps/android/gradlew";
        fs::create_dir_all(root.join("apps/android"))?;
        let bytes = br##"#!/bin/sh
[ -z "${EQM_S103_AMBIENT_MARKER+x}" ] || exit 71
[ "$PATH" = /eqm-fixture/native-tools:/usr/bin ] || exit 72
[ "$TZ" = UTC ] || exit 73
[ "$EQM_S103_TOKEN" = 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef ] || exit 74
printf '%s' "$EQM_S103_TOKEN"
printf '%s' "$EQM_S103_TOKEN" >&2
if [ -f malformed-secret ]; then
    printf '{"%s' "$EQM_S103_TOKEN" > "$5"
    exit 0
fi
message=null
attachments='[]'
if [ -f leak-message ]; then
    message='"\u0030123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"'
fi
if [ -f leak-digest ]; then
    attachments='[{"name":"fixture.txt","media_type":"text/plain","digest":"sha256:'"$EQM_S103_TOKEN"'","size":1}]'
fi
/bin/cat > "$5" <<JSON
{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json","selector":{"kind":"test","framework":"junit","test_id":"signupIdentifierDefaultsToEmail","suite":null},"attempts":[{"number":1,"outcome":"passed","started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","message":$message}],"counts":{"selected":1,"passed":1,"failed":0,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","attachments":$attachments}
JSON
"##;
        fs::write(root.join(program), bytes)?;
        fs::set_permissions(root.join(program), fs::Permissions::from_mode(0o700))?;
        initialize_fixture_git(root)?;

        let runner = RunnerId::new("runner.android")?;
        let token = EnvironmentName::new("EQM_S103_TOKEN")?;
        let mut host = fixture_host(root, "apps/android", runner.as_str(), program, bytes)?;
        host.trusted_path = Some(path.into());
        host.secret_references.insert(
            runner.clone(),
            BTreeMap::from([(token.clone(), reference.clone())]),
        );
        let args = [
            "verify",
            "--target",
            "android",
            "--format",
            "json",
            "--no-progress",
        ];
        let parsed = |dry_run: bool| -> Result<_, Box<dyn Error>> {
            let ParseOutcome::Run(parsed) =
                parse(args.into_iter().chain(dry_run.then_some("--dry-run")))?
            else {
                return Err("unexpected help".into());
            };
            Ok(parsed)
        };
        let provider = FixtureProvider {
            reference: reference.clone(),
            calls: Cell::new(0),
            value: Some(CREDENTIAL),
        };
        let preview = execute_with_host(parsed(true)?, root, Some(&host), None, Some(&provider))?;
        assert_eq!(preview.exit_code, 0);
        let rendered = crate::renderer::render(&preview.payload, crate::cli::OutputFormat::Json)?;
        let preview_json = std::str::from_utf8(rendered.bytes())?;
        assert!(preview_json.contains(reference.as_str()));
        assert!(!preview_json.contains(CREDENTIAL));
        let mut human_request = parsed(true)?;
        human_request.global.format = crate::cli::OutputFormat::Human;
        let human = execute_with_host(human_request, root, Some(&host), None, Some(&provider))?;
        assert_eq!(human.exit_code, 0);
        assert!(human.payload.human.contains(reference.as_str()));
        assert!(!human.payload.human.contains(CREDENTIAL));
        assert_eq!(provider.calls.get(), 0);
        let denied = |host: &LocalHostPolicy,
                      approval: Option<&LocalPlanApproval>,
                      provider: Option<&dyn HostSecretProvider>,
                      expected: HostExecutionError|
         -> Result<(), Box<dyn Error>> {
            let error = execute_with_host(parsed(false)?, root, Some(host), approval, provider)
                .err()
                .ok_or("disallowed worker ran")?;
            assert_eq!(error.downcast_ref::<HostExecutionError>(), Some(&expected));
            assert!(!root.join(".eqm").exists());
            Ok(())
        };
        denied(
            &host,
            None,
            Some(&provider),
            HostExecutionError::EnvironmentDenied,
        )?;
        host.environment.insert(EnvironmentName::new("TZ")?);
        let approval = fixture_approval(args, root, &host)?;
        let mut other_host = host.clone();
        other_host.secret_references.insert(
            runner,
            BTreeMap::from([(token, SecretProviderRef::new("secret://fixture/other")?)]),
        );
        denied(
            &other_host,
            Some(&approval),
            Some(&provider),
            HostExecutionError::SecretDenied,
        )?;
        let error = execute_with_host(parsed(false)?, root, Some(&host), None, Some(&provider))
            .err()
            .ok_or("unapproved worker ran")?;
        assert_eq!(
            error.downcast_ref::<AcquisitionError>(),
            Some(&AcquisitionError::Unauthorized)
        );
        denied(
            &host,
            Some(&approval),
            None,
            HostExecutionError::SecretProviderUnavailable,
        )?;
        assert_eq!(provider.calls.get(), 0);
        let missing = FixtureProvider {
            reference,
            calls: Cell::new(0),
            value: None,
        };
        denied(
            &host,
            Some(&approval),
            Some(&missing),
            HostExecutionError::SecretUnavailable,
        )?;
        assert_eq!(missing.calls.get(), 1);
        let execution = execute_with_host(
            parsed(false)?,
            root,
            Some(&host),
            Some(&approval),
            Some(&provider),
        )?;
        assert_eq!(provider.calls.get(), 1);
        assert_eq!(execution.exit_code, 7);
        assert!(!execution.payload.human.contains(CREDENTIAL));
        assert!(!execution.payload.json.to_string().contains(CREDENTIAL));
        let results = fs::read_dir(root.join(".eqm/results"))?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(results.len(), 1);
        let persisted = fs::read_to_string(results[0].path())?;
        assert!(!persisted.contains(CREDENTIAL));

        for trigger in ["leak-message", "leak-digest"] {
            let marker = root.join("apps/android").join(trigger);
            fs::write(&marker, [])?;
            let error = execute_with_host(
                parsed(false)?,
                root,
                Some(&host),
                Some(&approval),
                Some(&provider),
            )
            .err()
            .ok_or("secret-bearing result was accepted")?;
            assert_eq!(
                error.to_string(),
                "runner result contains a configured secret"
            );
            fs::remove_file(marker)?;
        }
        let malformed = root.join("apps/android/malformed-secret");
        fs::write(&malformed, [])?;
        let error = execute_with_host(
            parsed(false)?,
            root,
            Some(&host),
            Some(&approval),
            Some(&provider),
        )
        .err()
        .ok_or("malformed secret-bearing result was accepted")?;
        assert_eq!(
            error.downcast_ref::<eqm_runner::OutputRedactionError>(),
            Some(&eqm_runner::OutputRedactionError::InvalidResult)
        );
        assert!(!format!("{error:?} {error}").contains(CREDENTIAL));
        assert!(error.source().is_none());
        fs::remove_file(malformed)?;
        assert_eq!(fs::read_to_string(results[0].path())?, persisted);
        assert_eq!(fs::read_dir(root.join(".eqm/results"))?.count(), 1);
        let work = root.join(".eqm/work/binding.android.auth_signup/identifier_behavior");
        let retired = fs::read_dir(work)?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(retired.len(), 4);
        assert!(
            retired
                .iter()
                .all(|file| fs::read(file.path()).is_ok_and(|bytes| bytes.is_empty()))
        );
        Ok(())
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn approved_worker_results_reject_replacements_and_unusable_payloads()
    -> Result<(), Box<dyn Error>> {
        use eqm_application::storage::sqlite::{RunState, StoreEvidenceIndex};
        use eqm_application::storage::{StoreLocation, initialize_store_roots};
        use std::os::unix::fs::PermissionsExt as _;

        let args = [
            "verify",
            "--target",
            "android",
            "--format",
            "json",
            "--no-progress",
        ];
        let valid = r#"{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json","selector":{"kind":"test","framework":"junit","test_id":"signupIdentifierDefaultsToEmail","suite":null},"attempts":[{"number":1,"outcome":"passed","started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","message":null}],"counts":{"selected":1,"passed":1,"failed":0,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","attachments":[]}"#;
        let wrong_selector = valid.replace("signupIdentifierDefaultsToEmail", "differentCase");
        let replace = format!(
            "/bin/mv \"$5\" \"$5.original\" || exit 91\n/bin/cat > \"$5\" <<'OUTPUT'\n{valid}\nOUTPUT"
        );
        let wrong_selector = format!("/bin/cat > \"$5\" <<'OUTPUT'\n{wrong_selector}\nOUTPUT");
        let huge = format!(
            "/bin/dd if=/dev/null of=\"$5\" bs=1 count=0 seek={}",
            MAX_RESULT_BYTES + 1
        );
        let symlink = r#"/bin/mv "$5" "$5.original" || exit 91
/bin/ln -s "$PWD/../protected-result" "$5""#;
        let malformed = r#"printf '{' > "$5""#;
        for (case, command) in [
            ("replaced", replace.as_str()),
            ("symlink", symlink),
            ("oversized", huge.as_str()),
            ("selector", wrong_selector.as_str()),
            ("malformed", malformed),
        ] {
            let repository = crate::test_support::example_repository()?;
            let root = repository.path();
            let executable = root.join("apps/android/gradlew");
            fs::create_dir_all(executable.parent().ok_or("fixture runner parent")?)?;
            let sentinel = root.join("apps/protected-result");
            fs::write(&sentinel, b"retained evidence")?;
            let script =
                format!("#!/bin/sh\nset -e\n{command}\n/usr/bin/touch ../worker-finished\n");
            fs::write(&executable, &script)?;
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
            let host = fixture_host(
                root,
                "apps/android",
                "runner.android",
                "apps/android/gradlew",
                script.as_bytes(),
            )?;
            initialize_fixture_git(root)?;
            let approval = fixture_approval(args, root, &host)?;
            let ParseOutcome::Run(parsed) = parse(args)? else {
                return Err("unexpected help".into());
            };
            let error = execute_with_host(parsed, root, Some(&host), Some(&approval), None)
                .err()
                .ok_or("unsafe worker output accepted")?;
            let confinement = error.downcast_ref::<ConfinedReadError>();
            let normalized = error.downcast_ref::<TestResultReadError>();
            let result =
                root.join(".eqm/work/binding.android.auth_signup/identifier_behavior/result.json");
            match case {
                "replaced" => {
                    assert!(
                        matches!(confinement, Some(ConfinedReadError::Changed)),
                        "{error}"
                    );
                    assert_eq!(fs::read_to_string(result)?.trim_end(), valid);
                }
                "symlink" => {
                    assert!(
                        matches!(confinement, Some(ConfinedReadError::Symlink)),
                        "{error}"
                    );
                    assert!(fs::symlink_metadata(result)?.is_symlink());
                }
                "oversized" => {
                    assert!(
                        matches!(normalized, Some(TestResultReadError::TooLarge)),
                        "{error}"
                    );
                    assert!(!result.exists());
                }
                "selector" => {
                    assert!(
                        matches!(normalized, Some(TestResultReadError::SelectorMismatch)),
                        "{error}"
                    );
                    assert!(!result.exists());
                }
                _ => {
                    assert!(
                        matches!(normalized, Some(TestResultReadError::Protocol(_))),
                        "{error}"
                    );
                    assert!(!result.exists());
                }
            }
            assert!(root.join("apps/worker-finished").exists(), "{case}");
            assert!(
                root.join(".eqm/results").symlink_metadata().is_err(),
                "{case}"
            );
            assert_eq!(fs::read(&sentinel)?, b"retained evidence", "{case}");
            let repository_root = root.canonicalize()?;
            let store = initialize_store_roots(StoreLocation::Development {
                repository: &repository_root,
            })?;
            let mut index = StoreEvidenceIndex::open(&store)?;
            let plan = PlanId::new(format!(
                "local.{}",
                digest_id_segments(approval.plan_digest())
            ))?;
            let history = index.campaign_history(&plan)?;
            assert_eq!(history.len(), 1);
            let runs = history[0].runs();
            assert_eq!(runs.len(), 1);
            let detail = runs[0]
                .invocation()
                .ok_or("missing invocation detail on reopen")?;
            assert_eq!(detail.expected_cases, ["signupIdentifierDefaultsToEmail"]);
            assert_eq!(
                runs[0].state(),
                RunState::Terminal(eqm_application::AcquisitionOutcome::Failed)
            );
            assert_eq!(
                detail.terminal,
                Some(if case == "oversized" {
                    AcquisitionTerminal::OutputLimitExceeded
                } else {
                    AcquisitionTerminal::InvalidResult
                })
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preview_fingerprints_distinguish_large_binding_and_profile_revisions()
    -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let configuration = root.join("eqm.toml");
        let v1 = fs::read_to_string(&configuration)?
            .replace(
                "schemas/v2/manifest/workspace",
                "schemas/v1/manifest/workspace",
            )
            .replace(
                "\"eqm/contracts/**/*.toml\"",
                "\"eqm/contracts/auth.*.toml\", \"eqm/contracts/account.create.toml\"",
            );
        fs::write(configuration, v1)?;
        let executable = root.join("apps/android/gradlew");
        fs::create_dir_all(executable.parent().ok_or("fixture program parent")?)?;
        fs::write(&executable, b"#!/bin/sh\nexit 82\n")?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        let preview = |profile: &str| -> Result<AcquisitionPreviewDto, Box<dyn Error>> {
            let ParseOutcome::Run(parsed) = parse([
                "--profile",
                profile,
                "verify",
                "--dry-run",
                "--target",
                "android",
            ])?
            else {
                return Err("unexpected help".into());
            };
            let execution = execute(parsed, root)?;
            assert_eq!(execution.exit_code, 0);
            Ok(serde_json::from_value(
                execution.payload.json["result"]["plan"].clone(),
            )?)
        };
        let binding = root.join("eqm/bindings/android.auth_signup.toml");
        let original = fs::read_to_string(&binding)?;
        fs::write(
            &binding,
            original.replace("revision = 1", "revision = 9007199254740992"),
        )?;
        let first = preview("audience.default")?;
        fs::write(
            &binding,
            original.replace("revision = 1", "revision = 9007199254740993"),
        )?;
        let second = preview("audience.default")?;
        assert_eq!(first.workspace_digest, second.workspace_digest);
        assert_ne!(first.context_digest, second.context_digest);
        assert_ne!(first.plan_digest, second.plan_digest);
        fs::write(&binding, original)?;

        let profile = root.join("eqm/profiles/audience.default.toml");
        let original = fs::read_to_string(&profile)?;
        fs::write(
            profile,
            original.replace("revision = 1", "revision = 9007199254740992"),
        )?;
        fs::write(
            root.join("eqm/profiles/audience.next.toml"),
            original.replace("revision = 1", "revision = 9007199254740993"),
        )?;
        let first = preview("audience.default@9007199254740992")?;
        let second = preview("audience.default@9007199254740993")?;
        assert_eq!(first.workspace_digest, second.workspace_digest);
        assert_ne!(first.context_digest, second.context_digest);
        assert_ne!(first.plan_digest, second.plan_digest);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn runner_authority_binds_independently_approved_executable_bytes() -> Result<(), Box<dyn Error>>
    {
        use eqm_domain::{
            ArgumentTemplate, DurationMillis, EnvironmentBinding, EnvironmentName,
            EnvironmentSource, Extensions, PositiveCount, RepoPath, Revision, RunnerBackend,
            RunnerDefinition, RunnerId, RunnerLimits, RunnerProgram, SelectorText,
        };

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let relative = "bin/runner";
        let absolute = root.join(relative);
        fs::create_dir_all(absolute.parent().ok_or("program parent")?)?;
        fs::write(&absolute, b"#!/bin/sh\nexit 0\n")?;
        let definition_for = |environment| -> Result<RunnerDefinition, Box<dyn Error>> {
            Ok(RunnerDefinition::new(
                RunnerId::new("runner.tests")?,
                Revision::new(1)?,
                vec!["owner://team/platform".parse()?],
                RunnerBackend::Local,
                RunnerProgram::Repository(RepoPath::new(relative)?),
                vec![ArgumentTemplate::SelectorJson],
                None,
                environment,
                Vec::new(),
                RunnerLimits::new(
                    DurationMillis::new(30_000)?,
                    PositiveCount::new(1_024)?,
                    None,
                )?,
                Vec::new(),
                Extensions::default(),
            )?)
        };
        let definition = definition_for(Vec::new())?;

        let mut host = fixture_host(
            root,
            "bin",
            "runner.tests",
            relative,
            b"#!/bin/sh\nexit 0\n",
        )?;
        let target = RepoPath::new("bin")?;
        let literal = definition_for(vec![EnvironmentBinding::new(
            EnvironmentName::new("PATH")?,
            EnvironmentSource::Literal(SelectorText::new("relative")?),
        )?])?;
        assert!(matches!(
            host.resolve(root, &target, &literal),
            Err(HostExecutionError::EnvironmentDenied)
        ));
        assert!(!root.join(".eqm").exists());
        let (first, resolved_target) = host.resolve(root, &target, &definition)?;
        let later = RepoPath::new("later")?;
        fs::create_dir(root.join(later.as_str()))?;
        host.targets.insert(later.clone());
        host.resolve(root, &later, &definition)?;
        fs::rename(root.join(later.as_str()), root.join("unapproved"))?;
        std::os::unix::fs::symlink(root.join("unapproved"), root.join(later.as_str()))?;
        assert!(matches!(
            host.resolve(root, &later, &definition),
            Err(HostExecutionError::PathDenied)
        ));
        fs::write(&absolute, b"#!/bin/sh\nexit 1\n")?;
        let bindings = InvocationBindings::new(resolved_target, "{}", root.join("fixture-result"))?;
        let context = LocalExecutionContext {
            workspace_root: root.to_path_buf(),
            trusted_path: "".into(),
            secrets: BTreeMap::new(),
            cancellation: CancellationToken::default(),
        };
        assert!(matches!(
            dispatch_acquisition(
                &first,
                &bindings,
                AcquisitionBackend::Local {
                    context: &context,
                    locked_program: None,
                },
            ),
            Err(eqm_application::acquisition::BackendExecutionError::Local(
                eqm_runner::LocalExecutionError::ProgramDigestMismatch
            ))
        ));
        let (unchanged, _) = host.resolve(root, &target, &definition)?;
        assert_eq!(first.identity_v2(), unchanged.identity_v2());
        host = fixture_host(
            root,
            "bin",
            "runner.tests",
            relative,
            b"#!/bin/sh\nexit 1\n",
        )?;
        let (second, _) = host.resolve(root, &target, &definition)?;
        assert_ne!(first.identity_v2(), second.identity_v2());
        assert_ne!(first.canonical_bytes(), second.canonical_bytes());

        host.allow_ambient_network = false;
        assert!(matches!(
            host.resolve(root, &target, &definition),
            Err(HostExecutionError::AmbientAccessDenied)
        ));
        host.allow_ambient_network = true;
        let runner = host
            .runners
            .get_mut(definition.id())
            .ok_or("fixture authority")?;
        runner.maximum_timeout = DurationMillis::new(1)?;
        assert!(matches!(
            host.resolve(root, &target, &definition),
            Err(HostExecutionError::Runner(
                eqm_runner::RunnerResolutionError::TimeoutExceedsAuthority
            ))
        ));
        fs::remove_file(&absolute)?;
        std::os::unix::fs::symlink(root.join("missing"), &absolute)?;
        assert!(matches!(
            host.resolve(root, &target, &definition),
            Err(HostExecutionError::PathDenied)
        ));
        Ok(())
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn fake_runner_writes_one_valid_immutable_result() -> Result<(), Box<dyn Error>> {
        use eqm_application::storage::sqlite::{
            CampaignHistoryError, IndexRebuildError, IndexRebuildLimits, StoreEvidenceIndex,
        };
        use eqm_application::storage::{StoreLocation, initialize_store_roots};
        use std::num::NonZeroUsize;
        use std::os::unix::fs::PermissionsExt as _;

        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/android-ios");
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::copy(source.join("eqm.toml"), root.join("eqm.toml"))?;
        fs::copy(source.join("eqm.lock"), root.join("eqm.lock"))?;
        copy_tree(&source.join("eqm"), &root.join("eqm"))?;
        fs::create_dir_all(root.join("apps/android"))?;
        let script = root.join("apps/android/gradlew");
        fs::write(
            &script,
            r##"#!/bin/sh
if [ -f ../attempt-protected-write ]; then
    printf 'modified\n' > ../../protected.fixture || exit 1
fi
printf 'android\n' >> ../execution-order || exit 1
if [ -f ../inject-manifest-replacement ]; then
    /bin/cp ../changed-runner.toml ../../eqm/runners/runner.ios.toml || exit 1
    /usr/bin/touch ../first-edited-manifest || exit 1
fi
if [ -f ../inject-path-replacement ]; then
    /bin/mv ../ios ../unapproved || exit 1
    /bin/ln -s unapproved ../ios || exit 1
    /usr/bin/touch ../first-replaced || exit 1
fi
printf '%s' "$5" > ../observed-result-path || exit 1
/bin/cat > "$5" <<'JSON'
{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json","selector":{"kind":"test","framework":"junit","test_id":"signupIdentifierDefaultsToEmail","suite":null},"attempts":[{"number":1,"outcome":"passed","started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","message":null}],"counts":{"selected":1,"passed":1,"failed":0,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","attachments":[]}
JSON
"##,
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
        let second_script = root.join("apps/ios/bin/run-xctest");
        fs::create_dir_all(second_script.parent().ok_or("runner parent")?)?;
        let second_bytes = br##"#!/bin/sh
printf 'ios\n' >> ../execution-order || exit 1
/usr/bin/touch ../second-started || exit 1
if [ -f ../hold-second ]; then
    exec /bin/sleep 12
fi
/bin/cat > "$6" <<'JSON'
{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json","selector":{"kind":"test","framework":"xctest","test_id":"testSignupIdentifierDefaultsToEmail","suite":null},"attempts":[{"number":1,"outcome":"passed","started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","message":null}],"counts":{"selected":1,"passed":1,"failed":0,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","attachments":[]}
JSON
"##;
        fs::write(&second_script, second_bytes)?;
        fs::set_permissions(&second_script, fs::Permissions::from_mode(0o700))?;
        initialize_fixture_git(root)?;
        let args = [
            "verify",
            "--unit",
            "account.create.signup.identifier",
            "--target",
            "android",
            "--format",
            "json",
            "--no-progress",
        ];
        let ParseOutcome::Run(parsed) = parse(args)? else {
            return Err("unexpected help".into());
        };
        assert!(
            matches!(execute(parsed, root), Err(error) if matches!(error.downcast_ref::<HostExecutionError>(), Some(HostExecutionError::MissingAuthority)))
        );
        assert!(!root.join(".eqm").exists());
        let ParseOutcome::Run(parsed) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let mut host = fixture_host(
            root,
            "apps/android",
            "runner.android",
            "apps/android/gradlew",
            &fs::read(&script)?,
        )?;
        host.trusted_path = Some("/bin:relative".into());
        let ParseOutcome::Run(untrusted) = parse(args)? else {
            return Err("unexpected help".into());
        };
        assert!(
            matches!(execute_with_host(untrusted, root, Some(&host), None, None), Err(error) if matches!(error.downcast_ref::<HostExecutionError>(), Some(HostExecutionError::EnvironmentDenied)))
        );
        assert!(!root.join(".eqm").exists());
        host.trusted_path = Some("/usr/bin:/bin".into());
        let ParseOutcome::Run(offline) = parse(args.into_iter().chain(["--offline"]))? else {
            return Err("unexpected help".into());
        };
        assert!(
            matches!(execute_with_host(offline, root, Some(&host), None, None), Err(error) if error.to_string().contains("network-enforced backend"))
        );
        assert!(!root.join(".eqm").exists());
        let approval = fixture_approval(args, root, &host)?;
        let mut isolated_host = host.clone();
        isolated_host.protection = eqm_application::host_execution::WorkerProtection::Isolated;
        let isolated_approval = fixture_approval(args, root, &isolated_host)?;
        let protected = root.join("protected.fixture");
        let trigger = root.join("apps/attempt-protected-write");
        fs::write(&protected, b"protected")?;
        fs::write(&trigger, [])?;
        let ParseOutcome::Run(isolated) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let denied_isolation = execute_with_host(
            isolated,
            root,
            Some(&isolated_host),
            Some(&isolated_approval),
            None,
        )
        .err()
        .ok_or("unsupported isolated worker ran")?;
        assert_eq!(
            denied_isolation.downcast_ref::<HostExecutionError>(),
            Some(&HostExecutionError::IsolationUnavailable)
        );
        assert_eq!(fs::read(protected)?, b"protected");
        assert!(!root.join("apps/execution-order").exists());
        assert!(!root.join(".eqm").exists());
        fs::remove_file(trigger)?;
        let denied = |args: &[&str],
                      authority: &LocalHostPolicy,
                      grant: Option<&LocalPlanApproval>|
         -> Result<(), Box<dyn Error>> {
            let ParseOutcome::Run(request) = parse(args.iter().copied())? else {
                return Err("unexpected help".into());
            };
            let error = execute_with_host(request, root, Some(authority), grant, None)
                .err()
                .ok_or("unapproved invocation ran")?;
            assert_eq!(
                error.downcast_ref::<AcquisitionError>(),
                Some(&AcquisitionError::Unauthorized)
            );
            assert!(!root.join(".eqm").exists());
            assert!(!root.join("apps/observed-result-path").exists());
            Ok(())
        };
        denied(&args, &host, None)?;
        denied(&["verify", "--target", "android"], &host, Some(&approval))?;
        let mut different_host = host.clone();
        different_host.trusted_path = Some("/bin:/usr/bin".into());
        denied(&args, &different_host, Some(&approval))?;

        let manifest_path = root.join("eqm/runners/runner.android.toml");
        let manifest = fs::read_to_string(&manifest_path)?;
        fs::write(
            &manifest_path,
            manifest.replace("connectedCheck", "changedArgument"),
        )?;
        denied(&args, &host, Some(&approval))?;
        fs::write(&manifest_path, &manifest)?;
        let approved_program = fs::read(&script)?;
        fs::write(&script, b"#!/bin/sh\nexit 29\n")?;
        denied(&args, &host, Some(&approval))?;
        fs::write(&script, approved_program)?;

        let execution = execute_with_host(parsed, root, Some(&host), Some(&approval), None)?;
        assert_eq!(execution.exit_code, 7);
        let results = fs::read_dir(root.join(".eqm/results"))?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(results.len(), 1);
        let bytes = fs::read(results[0].path())?;
        let persisted = EvidenceResultDto::from_json(&bytes)?;
        assert_eq!(persisted.claimed_trust, "untrusted_local");
        assert_eq!(
            persisted.producer,
            "producer://local/eqm/v1-development-dirty"
        );
        let order = fs::read(root.join("apps/execution-order"))?;
        let ParseOutcome::Run(check) = parse([
            "check",
            "--unit",
            "account.create.signup.identifier",
            "--target",
            "android",
            "--format",
            "json",
            "--no-progress",
        ])?
        else {
            return Err("check fixture request".into());
        };
        let checked = super::super::check::execute(check, root)?;
        assert!(
            checked.payload.json["result"]["findings"]
                .as_array()
                .ok_or("check findings")?
                .iter()
                .any(|finding| finding["evidence"] == persisted.result_digest
                    && finding["status"] == "failed")
        );
        assert!(
            checked.payload.json["diagnostics"]
                .as_array()
                .ok_or("check diagnostics")?
                .iter()
                .any(|diagnostic| diagnostic["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("Insufficient")))
        );
        assert_eq!(fs::read(root.join("apps/execution-order"))?, order);
        let budget = NonZeroUsize::new(4096).ok_or("fixture recovery budget")?;
        let recovery_limits = IndexRebuildLimits {
            rows: budget,
            manifest_bytes: budget,
            original_bytes: budget,
            directory_entries: budget,
        };
        let source_repository = root.canonicalize()?;
        let source_store = initialize_store_roots(StoreLocation::Development {
            repository: &source_repository,
        })?;
        let mut source_index = StoreEvidenceIndex::open(&source_store)?;
        let recovery = source_index.capture_rebuild_manifest(recovery_limits)?;
        let restored = tempfile::tempdir()?;
        let restored_repository = restored.path().canonicalize()?;
        let restored_store = initialize_store_roots(StoreLocation::Development {
            repository: &restored_repository,
        })?;
        let mut restored_index = StoreEvidenceIndex::open(&restored_store)?;
        assert!(matches!(
            restored_index.rebuild_from_manifest(recovery.bytes(), recovery.digest(), recovery_limits),
            Err(IndexRebuildError::AcquisitionResult { digest, .. }) if digest.to_string() == persisted.result_digest
        ));
        let restored_results = restored_repository.join(".eqm/results");
        fs::create_dir(&restored_results)?;
        let restored_result = restored_results.join(results[0].file_name());
        fs::write(&restored_result, b"corrupt result")?;
        assert!(matches!(
            restored_index.rebuild_from_manifest(
                recovery.bytes(),
                recovery.digest(),
                recovery_limits
            ),
            Err(IndexRebuildError::AcquisitionResult { .. })
        ));
        fs::write(&restored_result, &bytes)?;
        restored_index.rebuild_from_manifest(
            recovery.bytes(),
            recovery.digest(),
            recovery_limits,
        )?;
        let first_plan = PlanId::new(format!(
            "local.{}",
            digest_id_segments(approval.plan_digest())
        ))?;
        assert_eq!(
            restored_index.campaign_history(&first_plan)?,
            source_index.campaign_history(&first_plan)?
        );
        drop(source_index);
        let approved_output = root
            .canonicalize()?
            .join(".eqm/work/binding.android.auth_signup/identifier_behavior/result.json");
        assert_eq!(
            fs::read_to_string(root.join("apps/observed-result-path"))?,
            approved_output.to_str().ok_or("fixture output path")?
        );
        assert!(!approved_output.exists());

        let second = fixture_host(
            root,
            "apps/ios",
            "runner.ios",
            "apps/ios/bin/run-xctest",
            second_bytes,
        )?;
        host.targets.extend(second.targets);
        host.runners.extend(second.runners);
        let batch_args = [
            "verify",
            "--unit",
            "account.create.signup.identifier",
            "--format",
            "json",
            "--no-progress",
        ];
        let run_batch = |host: &LocalHostPolicy| -> Result<_, Box<dyn Error>> {
            let batch_approval = fixture_approval(batch_args, root, host)?;
            let ParseOutcome::Run(batch) = parse(batch_args)? else {
                return Err("unexpected help".into());
            };
            execute_with_host(batch, root, Some(host), Some(&batch_approval), None)
        };
        let launch_order = root.join("apps/execution-order");
        fs::remove_file(&launch_order)?;
        let mut stale_host = host.clone();
        let ios = stale_host
            .runners
            .get_mut(&eqm_domain::RunnerId::new("runner.ios")?)
            .ok_or("iOS authority")?;
        let program = ios
            .repository_programs
            .get_mut(&eqm_domain::RepoPath::new("apps/ios/bin/run-xctest")?)
            .ok_or("iOS executable")?;
        *program = Sha256Digest::hash_content(b"stale iOS executable");
        let error = run_batch(&stale_host)
            .err()
            .ok_or("later digest mismatch accepted")?;
        assert_eq!(
            error.downcast_ref::<AcquisitionError>(),
            Some(&AcquisitionError::Unauthorized)
        );
        assert!(!launch_order.exists());

        let ios_manifest = root.join("eqm/runners/runner.ios.toml");
        let original_runner = fs::read_to_string(&ios_manifest)?;
        fs::write(
            root.join("apps/changed-runner.toml"),
            original_runner.replace("Signup", "Altered"),
        )?;
        let manifest_switch = root.join("apps/inject-manifest-replacement");
        fs::write(&manifest_switch, [])?;
        let error = run_batch(&host)
            .err()
            .ok_or("later manifest substitution accepted")?;
        assert_eq!(
            error.downcast_ref::<AcquisitionError>(),
            Some(&AcquisitionError::Unauthorized)
        );
        assert!(root.join("apps/first-edited-manifest").exists());
        assert!(!root.join("apps/second-started").exists());
        assert_eq!(fs::read_to_string(&launch_order)?, "android\n");
        fs::remove_file(manifest_switch)?;
        fs::write(ios_manifest, original_runner)?;

        let ios_binding = root.join("eqm/bindings/ios.auth_signup.toml");
        let original_binding = fs::read_to_string(&ios_binding)?;
        fs::write(
            &ios_binding,
            original_binding.replace("binding.ios.auth_signup", "binding.android.auth_signup.ios"),
        )?;
        fs::remove_file(&launch_order)?;
        let ordered = run_batch(&host)?;
        assert_eq!(ordered.exit_code, 7);
        assert_eq!(fs::read_to_string(&launch_order)?, "ios\nandroid\n");
        fs::write(ios_binding, original_binding)?;
        fs::remove_file(root.join("apps/second-started"))?;

        fs::remove_dir_all(root.join(".eqm/results"))?;
        fs::remove_file(&launch_order)?;
        let batch_approval = fixture_approval(batch_args, root, &host)?;
        let run_cancellable_batch = |token: &CancellationToken| -> Result<_, Box<dyn Error>> {
            let ParseOutcome::Run(batch) = parse(batch_args)? else {
                return Err("unexpected help".into());
            };
            execute_authorized(batch, root, Some(&host), Some(&batch_approval), None, token)
        };
        let already_cancelled = CancellationToken::default();
        already_cancelled.cancel();
        let cancelled = run_cancellable_batch(&already_cancelled)?;
        assert_eq!(
            cancelled.exit_code,
            super::super::ACQUISITION_CANCELLED_EXIT
        );
        assert!(!launch_order.exists() && !root.join(".eqm/results").exists());

        let hold = root.join("apps/hold-second");
        fs::write(&hold, [])?;
        let cancellation = CancellationToken::default();
        let stop = cancellation.clone();
        let second_started = root.join("apps/second-started");
        let signal = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                if second_started.exists() {
                    stop.cancel();
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            stop.cancel();
            false
        });
        let execution = run_cancellable_batch(&cancellation);
        assert!(signal.join().map_err(|_| "cancellation fixture panicked")?);
        let execution = execution?;
        assert_eq!(
            execution.exit_code,
            super::super::ACQUISITION_CANCELLED_EXIT
        );
        assert_eq!(fs::read_to_string(&launch_order)?, "android\nios\n");
        let results = fs::read_dir(root.join(".eqm/results"))?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(results.len(), 1);
        let committed = EvidenceResultDto::from_json(&fs::read(results[0].path())?)?;
        assert_eq!(
            execution.payload.json["result"]["evidence_results"],
            serde_json::json!([committed.result_digest])
        );
        assert_eq!(committed.target, "android");
        assert!(execution.payload.human.contains("cancelled"));
        assert!(execution.payload.human.contains(&committed.result_digest));
        let result_digest = committed.result_digest.parse()?;
        let repository = root.canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &repository,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let plan = PlanId::new(format!(
            "local.{}",
            digest_id_segments(batch_approval.plan_digest())
        ))?;
        let history = index.campaign_history(&plan)?;
        assert!(history.iter().any(|campaign| {
            let terminals = campaign
                .runs()
                .iter()
                .filter_map(|run| run.invocation()?.terminal);
            terminals
                .clone()
                .any(|terminal| terminal == AcquisitionTerminal::Published(result_digest))
                && terminals
                    .clone()
                    .any(|terminal| terminal == AcquisitionTerminal::Cancelled)
        }));
        index.check_acquisition_result(result_digest)?;
        let parked_result = root.join(".eqm/parked-result.json");
        fs::rename(results[0].path(), &parked_result)?;
        assert!(matches!(
            index.check_acquisition_result(result_digest),
            Err(CampaignHistoryError::ResultUnavailable(_))
        ));
        assert_eq!(index.campaign_history(&plan)?, history);
        fs::rename(parked_result, results[0].path())?;
        drop(index);
        assert_eq!(
            execution.payload.json["result"]["summary"],
            serde_json::json!({"unknown": 1})
        );
        fs::remove_file(hold)?;
        fs::remove_file(root.join("apps/second-started"))?;
        let cancelled_stage = root.join(".eqm/work/binding.ios.auth_signup");
        assert!(
            !cancelled_stage
                .join("identifier_behavior/result.json")
                .exists()
        );
        fs::remove_dir_all(cancelled_stage)?;

        fs::write(root.join("apps/inject-path-replacement"), [])?;
        let error = run_batch(&host).err().ok_or("stale target accepted")?;
        assert!(
            matches!(
                error.downcast_ref::<HostExecutionError>(),
                Some(HostExecutionError::PathDenied)
            ),
            "{error}"
        );
        assert!(root.join("apps/first-replaced").is_file());
        assert!(!root.join("apps/second-started").exists());
        assert!(!approved_output.exists());
        assert!(!root.join(".eqm/work/binding.ios.auth_signup").exists());
        Ok(())
    }

    #[cfg(unix)]
    fn copy_tree(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let target = destination.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_tree(&entry.path(), &target)?;
            } else {
                fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn initialize_fixture_git(root: &Path) -> Result<(), Box<dyn Error>> {
        git(root, &["init", "-q"])?;
        git(
            root,
            &[
                "remote",
                "add",
                "origin",
                "git@github.com:example/project.git",
            ],
        )?;
        git(root, &["add", "."])?;
        git(
            root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        )
    }

    #[cfg(unix)]
    fn git(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
        if Command::new("git")
            .args(arguments)
            .current_dir(root)
            .status()?
            .success()
        {
            Ok(())
        } else {
            Err("Git fixture command failed".into())
        }
    }
}
