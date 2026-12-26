//! Frozen verification plans and independently authorized native batches.

use super::{
    AcquisitionBackend, AcquisitionError, AcquisitionEvent, AcquisitionResultBudget,
    AcquisitionRunKey, AcquisitionTerminal, LocalPlanApproval, dispatch_acquisition,
    publish_acquisition_result, record_acquisition_event,
};
use crate::acquisition_preview::{
    AcquisitionPreviewInput, MAX_PREVIEW_INVOCATIONS, preview_invocation,
};
use crate::evaluation::local_acquisition_profiles;
use crate::host_execution::{HostExecutionError, HostSecretProvider, LocalHostPolicy};
use crate::session::{PreparedSession, SessionRequest};
use crate::source::{
    DevelopmentPathChanges, DevelopmentSource, inspect_development_source,
    native_batch_input_identity, prepare_development_commit_baseline,
    read_development_affected_changes,
};
use crate::{PolicySelectionRequest, PreparedObligations};
use eqm_domain::{
    AttemptAggregate, Binding, CampaignId, Diagnostic, DiagnosticCode, EvidenceKind,
    EvidenceSelector, EvidenceSpecification, ExtensionValue, Facet, FullRequirementId, PlanId,
    RunId, Severity, Sha256Digest, SourceCommit, TargetId, TrustLevel, UnitId, UtcInstant,
    WorkingDirectoryTemplate,
};
use eqm_engine::{ObligationDerivation, ScopeSubject, UnresolvedReason};
use eqm_manifest::confined::ConfinedFile;
use eqm_protocol::{
    AcquisitionPreviewDto, AttachmentDto, EvidencePayloadDto, EvidenceResultDto,
    EvidenceSelectorDto, PlanResolutionErrorDto, ProfileValueDto,
};
use eqm_runner::{
    CancellationToken, InvocationBindings, LocalExecutionContext, NormalizedTestResult,
    OutputRedaction, TestResultReadError,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};

/// The operator's selected development scope and display filters.
pub struct VerificationScope<'a> {
    /// Exact policy, profile and scenario selection request.
    pub selection: &'a PolicySelectionRequest,
    /// Optional exact unit filter.
    pub unit: Option<&'a str>,
    /// Optional exact target filter.
    pub target: Option<&'a str>,
    /// Whether execution needs an independently enforced offline boundary.
    pub offline: bool,
}

type SelectedInvocation<'a> = (&'a Binding, &'a EvidenceSpecification);
type AffectedCoordinate<'a> = (&'a FullRequirementId, Facet, Option<&'a TargetId>);

struct VerificationImpact {
    baseline: SourceCommit,
    git: PathBuf,
    changes: DevelopmentPathChanges,
    digest: Sha256Digest,
    diagnostics: Vec<Diagnostic>,
}

/// Canonical development selection shared by inspection and authorized execution.
pub struct PreparedVerificationPlan<'a> {
    session: &'a PreparedSession,
    scope: PreparedObligations<'a>,
    selected: Vec<SelectedInvocation<'a>>,
    shared_with_previous: Vec<bool>,
    profiles: Vec<ProfileValueDto>,
    approval_workspace: Sha256Digest,
    context_digest: Sha256Digest,
    offline: bool,
    impact: Option<VerificationImpact>,
}

/// Prepares one selection without running a worker or resolving secret values.
pub fn prepare_verification_plan<'a>(
    session: &'a PreparedSession,
    options: &VerificationScope<'_>,
) -> Result<PreparedVerificationPlan<'a>, Box<dyn Error>> {
    prepare_verification_selection(session, options, None)
}

/// Prepares verification work against the verified archive of an exact local commit.
pub fn prepare_affected_verification_plan<'a>(
    session: &'a PreparedSession,
    options: &VerificationScope<'_>,
    request: &SessionRequest,
    commit: &SourceCommit,
) -> Result<PreparedVerificationPlan<'a>, Box<dyn Error>> {
    let baseline = prepare_development_commit_baseline(session, request, commit, true)?;
    prepare_verification_selection(session, options, Some((&baseline, commit)))
}

fn prepare_verification_selection<'a>(
    session: &'a PreparedSession,
    options: &VerificationScope<'_>,
    baseline: Option<(&PreparedSession, &SourceCommit)>,
) -> Result<PreparedVerificationPlan<'a>, Box<dyn Error>> {
    let graph = session.finalized().graph();
    if let Some(unit) = options.unit
        && !graph.surfaces().keys().any(|id| id.as_str() == unit)
    {
        return Err(AcquisitionError::UnknownUnit.into());
    }
    if let Some(target) = options.target
        && !graph.targets().keys().any(|id| id.as_str() == target)
    {
        return Err(AcquisitionError::UnknownTarget.into());
    }
    let (scope, identities) =
        crate::prepare_development_scope(session.finalized(), options.selection)?;
    let profiles = local_acquisition_profiles(scope.selection())?;
    let (impact, affected) = if let Some((baseline, commit)) = baseline {
        let git = Path::new("/usr/bin/git").canonicalize()?;
        let changes = read_development_affected_changes(session.repository_root(), &git, commit)?;
        let analysis = crate::query::analyze_prepared_impact(
            session,
            baseline,
            &scope,
            &identities,
            changes.clone(),
        )?;
        let unresolved_requirements = scope
            .derivation()
            .unresolved
            .iter()
            .filter(|coordinate| {
                matches!(
                    coordinate.reason,
                    UnresolvedReason::UnknownApplicability
                        | UnresolvedReason::UnknownParticipation
                        | UnresolvedReason::MissingScopeAuthority
                )
            })
            .map(|coordinate| &coordinate.requirement)
            .collect::<BTreeSet<_>>();
        let unresolved = graph
            .bindings()
            .values()
            .flat_map(|binding| binding.evidence().values())
            .filter(|specification| specification.runner().is_some())
            .any(|specification| {
                specification
                    .requirements()
                    .iter()
                    .any(|requirement| unresolved_requirements.contains(requirement))
            });
        let affected = (!analysis.result.conservative && !unresolved).then(|| {
            identities
                .identities()
                .iter()
                .filter(|(_, identity)| analysis.result.obligations.contains(&identity.reference()))
                .map(|(key, _)| {
                    let target = match &key.subject {
                        ScopeSubject::Target(target) => Some(target),
                        _ => None,
                    };
                    (&key.requirement, key.facet, target)
                })
                .collect::<BTreeSet<AffectedCoordinate<'_>>>()
        });
        let reasons: Vec<_> = analysis
            .fallback_reasons
            .iter()
            .map(|reason| reason.explanation())
            .collect();
        let observation = changes
            .observation_digest
            .ok_or("missing affected Git observation")?;
        let digest = Sha256Digest::hash_content(&serde_json::to_vec(&(
            "eqm:verification-impact:v1",
            commit.as_str(),
            &analysis.result,
            reasons,
            unresolved,
            observation.to_string(),
        ))?);
        let mut diagnostics = analysis.diagnostics()?;
        if unresolved {
            diagnostics.push(Diagnostic::new(
                DiagnosticCode::from_number(504).ok_or("diagnostic code")?,
                Severity::Note,
                "Affected verification retained the ordinary invocation scope because a required coordinate is unresolved.",
                None,
                Vec::new(),
                None,
            )?);
        }
        (
            Some(VerificationImpact {
                baseline: commit.clone(),
                git,
                changes,
                digest,
                diagnostics,
            }),
            affected,
        )
    } else {
        (None, None)
    };
    let mut selected = Vec::new();
    for binding in graph.bindings().values().filter(|binding| {
        options
            .unit
            .is_none_or(|value| binding.unit().as_str() == value)
            && options
                .target
                .is_none_or(|value| binding.target().as_str() == value)
    }) {
        for specification in binding.evidence().values().filter(|value| {
            value.runner().is_some()
                && affected.as_ref().is_none_or(|affected| {
                    value.requirements().iter().any(|requirement| {
                        value.facets().iter().any(|facet| {
                            affected.contains(&(requirement, *facet, Some(binding.target())))
                                || affected.contains(&(requirement, *facet, None))
                        })
                    })
                })
        }) {
            if selected.len() == MAX_PREVIEW_INVOCATIONS {
                return Err("acquisition preview exceeds the invocation limit".into());
            }
            selected.push((binding, specification));
        }
    }
    selected.sort_by_cached_key(|(binding, specification)| {
        format!("{}:{}", binding.id(), specification.id())
    });
    let mut impact = impact;
    if let Some(impact) = &mut impact {
        impact.diagnostics.push(Diagnostic::new(
            DiagnosticCode::from_number(505).ok_or("diagnostic code")?,
            Severity::Note,
            format!(
                "Affected verification selected {} invocations against Git baseline {}.",
                selected.len(),
                impact.baseline.as_str(),
            ),
            None,
            Vec::new(),
            None,
        )?);
    }
    let policy = options.selection.policy().map(|policy| {
        policy.revision().map_or_else(
            || policy.id().to_string(),
            |revision| format!("{}@{revision}", policy.id()),
        )
    });
    let scenarios: BTreeSet<_> = options
        .selection
        .scope_bindings()
        .into_iter()
        .flat_map(|bindings| bindings.bindings())
        .map(|(requirement, scenario)| {
            format!("{requirement}={}@{}", scenario.id(), scenario.revision())
        })
        .collect();
    let approval_workspace = session.approval_workspace_digest()?;
    let context_digest = Sha256Digest::hash_content(&serde_json::to_vec(&(
        "eqm:acquisition-context:v1",
        approval_workspace.to_string(),
        &profiles,
        policy,
        scenarios,
        options.unit,
        options.target,
        options.offline,
    ))?);
    let context_digest = if let Some(impact) = &impact {
        Sha256Digest::hash_content(&serde_json::to_vec(&(
            "eqm:affected-acquisition-context:v1",
            context_digest.to_string(),
            impact.digest.to_string(),
        ))?)
    } else {
        context_digest
    };
    let shared_with_previous = plan_shared_executions(session, &selected);
    let context_digest = if shared_with_previous.iter().any(|shared| *shared) {
        Sha256Digest::hash_content(&serde_json::to_vec(&(
            "eqm:shared-native-execution:v1",
            context_digest.to_string(),
            &shared_with_previous,
        ))?)
    } else {
        context_digest
    };
    Ok(PreparedVerificationPlan {
        session,
        scope,
        selected,
        shared_with_previous,
        profiles,
        approval_workspace,
        context_digest,
        offline: options.offline,
        impact,
    })
}

fn plan_shared_executions(
    session: &PreparedSession,
    selected: &[SelectedInvocation<'_>],
) -> Vec<bool> {
    type Scope<'a> = (&'a UnitId, &'a FullRequirementId, Facet);
    let mut previous: Option<SelectedInvocation<'_>> = None;
    let mut scopes: BTreeSet<Scope<'_>> = BTreeSet::new();
    selected
        .iter()
        .map(|&(binding, specification)| {
            let admitted = specification.kind() == EvidenceKind::Test
                && matches!(
                    specification.selector(),
                    Some(EvidenceSelector::Test { .. })
                )
                && selected_runner(session, specification).is_ok_and(|runner| {
                    runner.cwd() != &WorkingDirectoryTemplate::ResultPath
                        && runner.secrets().is_empty()
                        && runner.extensions().values().iter().any(|(name, value)| {
                            name.as_str() == "dev.equivalencematrix.shared_native_test"
                                && value == &ExtensionValue::Boolean(true)
                        })
                });
            let specification_scopes =
                specification.requirements().iter().flat_map(|requirement| {
                    specification
                        .facets()
                        .iter()
                        .map(move |facet| (binding.unit(), requirement, *facet))
                });
            let shared = admitted
                && previous.is_some_and(|(prior_binding, prior)| {
                    prior_binding.target() == binding.target()
                        && prior.runner() == specification.runner()
                        && prior.selector() == specification.selector()
                })
                && specification_scopes
                    .clone()
                    .all(|scope| !scopes.contains(&scope));
            if !shared {
                scopes.clear();
            }
            if admitted {
                scopes.extend(specification_scopes);
            }
            previous = admitted.then_some((binding, specification));
            shared
        })
        .collect()
}

impl PreparedVerificationPlan<'_> {
    /// Reports the affected baseline, selected scope, and conservative fallback reasons.
    #[must_use]
    pub fn impact_diagnostics(&self) -> &[Diagnostic] {
        self.impact
            .as_ref()
            .map_or(&[], |impact| impact.diagnostics.as_slice())
    }

    fn recheck_impact(&self) -> Result<(), Box<dyn Error>> {
        if let Some(impact) = &self.impact
            && read_development_affected_changes(
                self.session.repository_root(),
                &impact.git,
                &impact.baseline,
            )? != impact.changes
        {
            return Err(AcquisitionError::Unauthorized.into());
        }
        Ok(())
    }

    /// Complete pre-evidence obligations, before display or acquisition filtering.
    #[must_use]
    pub const fn obligations(&self) -> &ObligationDerivation {
        self.scope.derivation()
    }

    /// Exact selected binding and specification references.
    #[must_use]
    pub fn selections(&self) -> BTreeSet<String> {
        self.selected
            .iter()
            .map(|(binding, specification)| format!("{}:{}", binding.id(), specification.id()))
            .collect()
    }

    /// Bounded read-only inspection of this exact plan.
    pub fn preview(&self) -> Result<AcquisitionPreviewDto, Box<dyn Error>> {
        self.preview_cancellable(&CancellationToken::default())
    }

    /// Bounded inspection that stops between invocation resolutions when canceled.
    pub fn preview_cancellable(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<AcquisitionPreviewDto, Box<dyn Error>> {
        prepare_preview(
            self.session,
            &self.selected,
            self.context_digest,
            self.offline,
            Some(cancellation),
        )
    }

    /// Evaluates the complete selected policy using retained evidence after the
    /// batch. Acquisition filters affect the selected runners and never shrink
    /// this policy denominator.
    pub fn evaluate_policy(
        &self,
        refreshed: &PreparedSession,
    ) -> Result<crate::evaluation::StoredDevelopmentEvaluation, Box<dyn Error>> {
        if refreshed.repository_root() != self.session.repository_root()
            || refreshed.approval_workspace_digest()? != self.approval_workspace
        {
            return Err(AcquisitionError::Unauthorized.into());
        }
        crate::evaluation::evaluate_stored_development(refreshed, &self.scope)
    }
}

/// Independent authority and cancellation for a prepared verification plan.
pub struct VerificationExecutionRequest<'a> {
    /// Original session inputs for verifying that the workspace still matches.
    pub preparation: &'a SessionRequest,
    /// Original workspace discovery start.
    pub start: &'a Path,
    /// Operator-approved host and worker limits.
    pub host: Option<&'a LocalHostPolicy>,
    /// Approval of the exact preview and host authority.
    pub approval: Option<&'a LocalPlanApproval>,
    /// Optional operator-authorized secret provider.
    pub secret_provider: Option<&'a dyn HostSecretProvider>,
    /// Cancellation observed across the whole batch.
    pub cancellation: &'a CancellationToken,
}

/// One exact original committed by the application acquisition boundary.
pub struct VerificationPublication {
    /// The committed immutable evidence digest.
    pub digest: Sha256Digest,
    /// Logical aggregate reported by the admitted worker.
    pub aggregate: AttemptAggregate,
    /// Whether the selected policy needs trust above this local acquisition.
    pub insufficient_trust: bool,
}

/// Terminal transport-independent result of the acquisition batch.
pub struct VerificationExecution {
    /// Exact publications committed before completion or cancellation.
    pub publications: Vec<VerificationPublication>,
    /// Cancellation was observed in the batch.
    pub cancelled: bool,
}

impl VerificationExecution {
    /// Keeps committed originals discoverable if a response fails after acquisition.
    pub fn preserve_publications(&self, cause: Box<dyn Error>) -> Box<dyn Error> {
        VerificationBatchError::after_publication(&self.publications, cause)
    }
}

/// A result was durably published but its exact terminal receipt needs retry.
#[derive(Debug)]
pub struct VerificationReceiptPending {
    repository: PathBuf,
    plan: PlanId,
    plan_digest: Sha256Digest,
    campaign: CampaignId,
    run: RunId,
    digest: Sha256Digest,
    cause: Box<dyn Error>,
}

impl VerificationReceiptPending {
    /// The exact original already committed before the receipt write failed.
    #[must_use]
    pub const fn evidence_digest(&self) -> Sha256Digest {
        self.digest
    }

    /// Retries the exact idempotent terminal write without rerunning the worker.
    /// The journal checks the intent and revalidates the installed original.
    pub fn retry(&self) -> Result<(), Box<dyn Error>> {
        record_acquisition_event(
            &self.repository,
            &AcquisitionRunKey {
                plan: &self.plan,
                plan_digest: self.plan_digest,
                campaign: &self.campaign,
                run: &self.run,
            },
            AcquisitionEvent::Terminal(AcquisitionTerminal::Published(self.digest)),
        )
    }
}

impl Display for VerificationReceiptPending {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "published verification evidence {} has a pending receipt for plan {}, campaign {}, run {}",
            self.digest, self.plan, self.campaign, self.run
        )
    }
}

impl Error for VerificationReceiptPending {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// An admitted worker finished without a successful execution outcome.
#[derive(Debug)]
pub struct VerificationWorkerError {
    runner: eqm_domain::RunnerId,
    outcome: eqm_runner::ExecutionOutcome,
}

impl VerificationWorkerError {
    /// The terminal outcome reported by the execution backend.
    #[must_use]
    pub const fn outcome(&self) -> eqm_runner::ExecutionOutcome {
        self.outcome
    }
}

impl Display for VerificationWorkerError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "runner `{}` failed with {:?}",
            self.runner, self.outcome
        )
    }
}

impl Error for VerificationWorkerError {}

/// A verification batch failed after one or more originals were published.
#[derive(Debug)]
pub struct VerificationBatchError {
    committed: Vec<Sha256Digest>,
    cause: Box<dyn Error>,
}

impl VerificationBatchError {
    fn after_publication(
        publications: &[VerificationPublication],
        cause: Box<dyn Error>,
    ) -> Box<dyn Error> {
        if publications.is_empty() {
            return cause;
        }
        Self {
            committed: publications.iter().map(|result| result.digest).collect(),
            cause,
        }
        .into()
    }

    /// Originals published by this batch before it failed.
    #[must_use]
    pub fn committed_evidence(&self) -> &[Sha256Digest] {
        &self.committed
    }
}

impl Display for VerificationBatchError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        self.cause.fmt(formatter)
    }
}

impl Error for VerificationBatchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// Executes the exact independently approved plan with bounded result reads and
/// a complete campaign journal. Missing authority leaves the workspace unchanged.
pub fn execute_verification_plan(
    prepared: &PreparedVerificationPlan<'_>,
    operation: &VerificationExecutionRequest<'_>,
) -> Result<VerificationExecution, Box<dyn Error>> {
    let VerificationExecutionRequest {
        preparation,
        start,
        host,
        approval,
        secret_provider,
        cancellation,
    } = *operation;
    let session = prepared.session;
    let plan = prepared.selected.as_slice();
    let offline = prepared.offline;
    let obligations = prepared.obligations();
    let selected_profiles = prepared.profiles.as_slice();
    let approval_workspace = prepared.approval_workspace;
    let context_digest = prepared.context_digest;
    if plan.is_empty() {
        return Err(AcquisitionError::EmptySelection.into());
    }
    if cancellation.is_cancelled() {
        return Ok(VerificationExecution {
            publications: Vec::new(),
            cancelled: true,
        });
    }
    let host = host.ok_or(HostExecutionError::MissingAuthority)?;
    if offline {
        return Err(AcquisitionError::OfflineUnavailable.into());
    }
    let candidate = prepare_preview(session, plan, context_digest, offline, None)?;
    let mut admitted = Vec::with_capacity(plan.len());
    for &(binding, specification) in plan {
        let definition = selected_runner(session, specification)?;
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
    recheck_workspace(session, preparation, start, approval_workspace)?;
    prepared.recheck_impact()?;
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
    let campaign = allocate_campaign()?;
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
            finish_batch_runs(registered, |run| {
                journal(
                    run,
                    AcquisitionEvent::Terminal(AcquisitionTerminal::Skipped),
                )
            })?;
            return Err(error);
        }
        registered.push(run);
    }
    let mut publications = Vec::new();
    let mut entered = BTreeSet::new();
    let mut result_budget = AcquisitionResultBudget::default();
    let mut previous_result: Option<CapturedNativeResult> = None;
    let batch_result = (|| -> Result<(), Box<dyn Error>> {
        for (
            position,
            ((binding, specification, definition, target, approved_program, _), secrets),
        ) in admitted.into_iter().zip(batch_secrets).enumerate()
        {
            if cancellation.is_cancelled() {
                break;
            }
            // Earlier processes may have changed later runner inputs or the workspace.
            let (resolved, target_root) =
                host.resolve(session.repository_root(), target, definition)?;
            let current = recheck_workspace(session, preparation, start, approval_workspace)?;
            prepared.recheck_impact()?;
            let selection = format!("{}:{}", binding.id(), specification.id());
            let approved = reviewed
                .get(selection.as_str())
                .ok_or(AcquisitionError::Unauthorized)?;
            let fresh = prepare_preview(
                &current,
                &[(binding, specification)],
                context_digest,
                offline,
                None,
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
                let context = LocalExecutionContext {
                    workspace_root: session.repository_root().to_path_buf(),
                    trusted_path: host.trusted_path.clone().unwrap_or_default(),
                    secrets,
                    cancellation: cancellation.clone(),
                };
                let redaction = OutputRedaction::new(&context.secrets);
                let shared = prepared.shared_with_previous[position];
                let has_follower = prepared.shared_with_previous.get(position + 1) == Some(&true);
                let native_inputs = ((shared || has_follower)
                    && approval.permits_shared_native_input(&selection, approved_program))
                .then(|| {
                    native_batch_input_identity(
                        &host.workspace,
                        &host.development_git,
                        before.source_commit(),
                    )
                })
                .flatten();
                let reuse = shared
                    && context.secrets.is_empty()
                    && native_inputs.is_some()
                    && previous_result.as_ref().is_some_and(|captured| {
                        captured.native_inputs == native_inputs
                            && captured.provenance == before
                            && captured.runner == resolved.digest()
                    });
                if !reuse {
                    let mut result_file = stage_result(
                        &host.workspace,
                        &approved.result_path,
                        !context.secrets.is_empty(),
                    )?;
                    let selector = specification.selector().ok_or("executable selector")?;
                    let selector_json =
                        serde_json::to_string(&EvidenceSelectorDto::from(selector))?;
                    let bindings =
                        InvocationBindings::new(target_root, &selector_json, result_file.path())?;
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
                                return Err(VerificationWorkerError {
                                    runner: runner_id.clone(),
                                    outcome,
                                }
                                .into());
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
                    let native_inputs = native_inputs.filter(|identity| {
                        has_follower
                            && native_batch_input_identity(
                                &host.workspace,
                                &host.development_git,
                                provenance.source_commit(),
                            ) == Some(*identity)
                    });
                    previous_result = Some(CapturedNativeResult {
                        normalized,
                        provenance,
                        observed_at: crate::host_evaluation_second()?,
                        runner: resolved.digest(),
                        native_inputs,
                    });
                }
                if cancellation.is_cancelled() {
                    terminal = AcquisitionTerminal::Cancelled;
                    return Ok(None);
                }
                let captured = previous_result
                    .as_ref()
                    .ok_or(AcquisitionError::Unauthorized)?;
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
                let aggregate = captured.normalized.execution().aggregate(minimum);
                let evidence =
                    evidence_value(session, binding, specification, selected_profiles, captured)?;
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
                Ok(Some(VerificationPublication {
                    digest: outcome.digest,
                    aggregate,
                    insufficient_trust,
                }))
            })();
            if prepared.shared_with_previous.get(position + 1) != Some(&true) {
                previous_result = None;
            }
            if let Err(cause) = record_acquisition_event(
                session.repository_root(),
                &key,
                AcquisitionEvent::Terminal(terminal),
            ) {
                let AcquisitionTerminal::Published(digest) = terminal else {
                    return Err(cause);
                };
                let pending = VerificationReceiptPending {
                    repository: session.repository_root().to_path_buf(),
                    plan: plan_id.clone(),
                    plan_digest,
                    campaign: campaign.clone(),
                    run: run.clone(),
                    digest,
                    cause,
                };
                if pending.retry().is_err() {
                    return Err(pending.into());
                }
            }
            let Some(published) = publication? else {
                break;
            };
            publications.push(published);
        }
        Ok(())
    })();
    let not_run = if cancellation.is_cancelled() {
        AcquisitionTerminal::Cancelled
    } else {
        AcquisitionTerminal::Skipped
    };
    let cleanup = finish_batch_runs(
        invocations.values().filter(|run| !entered.contains(*run)),
        |run| journal(run, AcquisitionEvent::Terminal(not_run)),
    );
    if let Err(cause) = batch_result.and(cleanup) {
        return Err(VerificationBatchError::after_publication(
            &publications,
            cause,
        ));
    }
    Ok(VerificationExecution {
        publications,
        cancelled: cancellation.is_cancelled(),
    })
}

fn recheck_workspace(
    original: &PreparedSession,
    request: &SessionRequest,
    start: &Path,
    expected: Sha256Digest,
) -> Result<PreparedSession, Box<dyn Error>> {
    let current = crate::session::prepare(request, start)?;
    if current.repository_root() != original.repository_root()
        || current.approval_workspace_digest()? != expected
    {
        return Err(AcquisitionError::Unauthorized.into());
    }
    Ok(current)
}

fn finish_batch_runs<'a>(
    runs: impl IntoIterator<Item = &'a RunId>,
    mut finish: impl FnMut(&RunId) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let mut failure = None;
    for run in runs {
        if let Err(error) = finish(run) {
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

fn allocate_campaign() -> Result<CampaignId, Box<dyn Error>> {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random)
            .map_err(|_| "cannot allocate acquisition campaign identity")?;
        Ok(CampaignId::new(format!(
            "local.{}",
            digest_id_segments(Sha256Digest::hash_content(&random))
        ))?)
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        Err(HostExecutionError::UnavailableBackend.into())
    }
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
    cancellation: Option<&CancellationToken>,
) -> Result<AcquisitionPreviewDto, Box<dyn Error>> {
    if selected.len() > MAX_PREVIEW_INVOCATIONS {
        return Err("acquisition preview exceeds the invocation limit".into());
    }
    let mut invocations = Vec::new();
    let mut unresolved = Vec::new();
    let mut remaining_bytes = 4 * eqm_domain::MAX_RAW_EVIDENCE_BYTES;
    let mut remaining_payload = eqm_domain::MAX_RAW_EVIDENCE_BYTES;
    for (binding, specification) in selected {
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Err("verification preview canceled".into());
        }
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
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return Err("verification preview canceled".into());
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

struct CapturedNativeResult {
    normalized: NormalizedTestResult,
    provenance: DevelopmentSource,
    observed_at: UtcInstant,
    runner: Sha256Digest,
    native_inputs: Option<Sha256Digest>,
}

fn evidence_value(
    session: &PreparedSession,
    binding: &eqm_domain::Binding,
    specification: &eqm_domain::EvidenceSpecification,
    profiles: &[ProfileValueDto],
    captured: &CapturedNativeResult,
) -> Result<Value, Box<dyn Error>> {
    let normalized = &captured.normalized;
    let provenance = &captured.provenance;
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
        runner_digest: Some(captured.runner.to_string()),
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
        observed_at: captured.observed_at.to_string(),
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
    let owned = crate::storage::create_verification_stage(root, relative)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn pending_receipt_requires_exact_original_and_is_idempotent() -> Result<(), Box<dyn Error>> {
        use crate::storage::sqlite::StoreEvidenceIndex;
        use crate::storage::{StoreLocation, initialize_store_roots};
        use serde_json::json;

        let fixture = tempfile::tempdir()?;
        let repository = fixture.path().canonicalize()?;
        let coordinate = Sha256Digest::hash_content(b"fixture coordinate").to_string();
        let mut value = json!({
            "schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/evidence-result.schema.json",
            "subject":{
                "repository":"https://example.test/eqm/fixture",
                "repository_id_digest":coordinate,
                "scope":{"kind":"target","target":"android"},
                "source_commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "build_id":null,"artifact_digest":null,"target_configuration_digest":coordinate
            },
            "target":"android","unit":"account.signup","requirements":["account.signup#works"],
            "facets":["behavior"],"kind":"release_record",
            "evidence_spec_digest":coordinate,"contract_digest":coordinate,"binding_digest":coordinate,
            "policy_digest":coordinate,"runner_digest":null,"adapter_digest":null,
            "runtime_facts_digest":null,"release_record_digest":coordinate,"profile_values":[],
            "producer":"producer://local/eqm/v1-development-unverified","claimed_trust":"untrusted_local",
            "observed_at":"2026-08-07T12:00:00Z",
            "payload":{"kind":"release_record","release_record_digest":coordinate},"attachments":[]
        });
        let digest = Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&value)?);
        value["id"] = json!(digest.to_string());
        value["result_digest"] = json!(digest.to_string());
        let publication =
            eqm_runner::persist_evidence_result(&repository, &serde_json::to_vec(&value)?)?;
        let pending = VerificationReceiptPending {
            repository,
            plan: PlanId::new("local.fixture")?,
            plan_digest: Sha256Digest::hash_content(b"fixture plan"),
            campaign: CampaignId::new("fixture.campaign")?,
            run: RunId::new("fixture.run")?,
            digest,
            cause: "simulated terminal write failure".into(),
        };
        let key = AcquisitionRunKey {
            plan: &pending.plan,
            plan_digest: pending.plan_digest,
            campaign: &pending.campaign,
            run: &pending.run,
        };
        record_acquisition_event(
            &pending.repository,
            &key,
            AcquisitionEvent::Started {
                selection: "binding.fixture:release",
                expected_cases: &[String::from("case")],
            },
        )?;
        assert!(pending.retry().is_err());
        record_acquisition_event(
            &pending.repository,
            &key,
            AcquisitionEvent::Publication(digest),
        )?;
        let parked = pending.repository.join("parked.json");
        fs::rename(&publication.path, &parked)?;
        assert!(pending.retry().is_err());
        fs::rename(parked, publication.path)?;
        pending.retry()?;
        pending.retry()?;

        let store = initialize_store_roots(StoreLocation::Development {
            repository: &pending.repository,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let history = index.campaign_history(&pending.plan)?;
        assert_eq!(
            history[0].runs()[0]
                .invocation()
                .and_then(|row| row.terminal),
            Some(AcquisitionTerminal::Published(digest))
        );
        Ok(())
    }

    #[test]
    fn batch_cleanup_attempts_each_remaining_receipt_after_a_write_failure()
    -> Result<(), Box<dyn Error>> {
        let first = RunId::new("run.first")?;
        let second = RunId::new("run.second")?;
        let mut attempted = Vec::new();
        let result = finish_batch_runs([&first, &second], |run| {
            attempted.push(run.clone());
            if run == &first {
                Err("first receipt write failed".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(attempted, [first, second]);
        assert_eq!(
            result.err().map(|error| error.to_string()).as_deref(),
            Some("first receipt write failed")
        );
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
}
