//! Explicit, separately-authorized acquisition and verification ports.
//!
//! Execution and verification are privileged capabilities. They are never
//! reachable from a read or evaluation path, have no default implementation,
//! and return explicit errors when the capability is missing or the request is
//! not authorized.

use crate::host_execution::LocalHostPolicy;
use crate::trust::{VerificationMaterialRole, VerificationRequest};
use eqm_domain::{
    AdapterDefinition, CampaignId, EvidenceSelector, MAX_RAW_EVIDENCE_BYTES, PlanId, RunId,
    RunnerBackend, RunnerLimits, Sha256Digest,
};
use eqm_manifest::confined::{ConfinedFile, ConfinedReadError, MAX_INGRESS_BATCH_BYTES};
use eqm_protocol::{AcquisitionPreviewDto, AdapterRequestDto, AdapterResponseDto};
pub use eqm_runner::{AcquisitionScheduler, ScheduleError, ScheduledJob, ScheduledOutcome};
use eqm_runner::{
    AdapterExecutionAuthority, AdapterInvocationError, CancellationToken, ContainerAuthority,
    ContainerError, ContainerPlan, EvidenceWriteError, EvidenceWriteOutcome, ExecutionReport,
    InvocationBindings, LocalExecutionContext, LocalExecutionError, LockedLocalProgram,
    MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS, MAX_RESULT_BYTES, NormalizedTestResult, ResolvedProgram,
    ResolvedRunner, TestResultReadError, execute_local_process, execute_locked_local_process,
    invoke_adapter, persist_evidence_result_cancellable, prepare_container_execution,
    read_test_result_for,
};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::path::Path;
use std::time::Instant;

mod verification;
pub use verification::{
    PreparedVerificationPlan, VerificationBatchError, VerificationExecution,
    VerificationExecutionRequest, VerificationPublication, VerificationReceiptPending,
    VerificationScope, VerificationWorkerError, execute_verification_plan,
    prepare_affected_verification_plan, prepare_verification_plan,
};

/// Operator-selected time and cancellation limits for material acquisition.
#[derive(Clone, Copy)]
pub struct MaterialAcquisitionLimits<'a> {
    /// Monotonic deadline for the complete retrieval.
    pub deadline: Instant,
    /// Operation cancellation passed into the authorized transport.
    pub cancellation: &'a CancellationToken,
}

impl MaterialAcquisitionLimits<'_> {
    /// Rejects work after cancellation or the deadline.
    pub fn check(self) -> Result<(), MaterialAcquisitionError> {
        if self.cancellation.is_cancelled() {
            return Err(MaterialAcquisitionError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(MaterialAcquisitionError::Deadline);
        }
        Ok(())
    }
}

/// Independently authorized acquisition transport for pinned verification originals.
pub trait VerificationMaterialSource {
    /// Delivers bounded chunks using the operator's configured transport.
    ///
    /// The source must use the deadline and cancellation for its I/O and
    /// finish or cancel all work before returning. The receiver may refuse a chunk.
    fn stream(
        &self,
        digest: Sha256Digest,
        role: VerificationMaterialRole,
        limits: MaterialAcquisitionLimits<'_>,
        receive: &mut dyn FnMut(&[u8]) -> Result<(), MaterialAcquisitionError>,
    ) -> Result<(), MaterialAcquisitionError>;
}

/// Results from explicit, bounded verification-material acquisition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaterialAcquisitionError {
    /// No source was authorized for this exact protected material.
    Denied,
    /// The selected source could not deliver the requested original.
    Unavailable,
    /// Required material exceeds the original or batch byte limit.
    Budget,
    /// The complete batch has no approved attempts left.
    Attempts,
    /// The acquisition deadline elapsed.
    Deadline,
    /// The acquisition was cancelled.
    Cancelled,
    /// Supplied bytes differ from the independently expected digest.
    Digest,
}

impl Display for MaterialAcquisitionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Denied => "verification material acquisition is unauthorized",
            Self::Unavailable => "verification material original is unavailable",
            Self::Budget => "verification material exceeded the byte budget",
            Self::Attempts => "verification material exhausted its authorized attempts",
            Self::Deadline => "verification material acquisition exceeded its deadline",
            Self::Cancelled => "verification material acquisition was cancelled",
            Self::Digest => "verification material differed from its protected digest",
        })
    }
}

impl Error for MaterialAcquisitionError {}

/// Cumulative byte and attempt allowances for explicitly authorized material acquisition.
pub struct MaterialAcquisitionBudget {
    remaining: usize,
    attempts: usize,
}

impl MaterialAcquisitionBudget {
    /// Sets the authorized number of transport attempts within the ingress byte allowance.
    #[must_use]
    pub const fn new(attempts: usize) -> Self {
        Self {
            remaining: MAX_INGRESS_BATCH_BYTES,
            attempts,
        }
    }

    /// Acquires one configured original. The caller rebuilds the protected request with it.
    pub fn acquire(
        &mut self,
        request: &VerificationRequest<'_>,
        digest: Sha256Digest,
        limits: MaterialAcquisitionLimits<'_>,
        source: Option<&dyn VerificationMaterialSource>,
    ) -> Result<Vec<u8>, MaterialAcquisitionError> {
        let role = *request
            .policy()
            .required_material
            .get(&digest)
            .ok_or(MaterialAcquisitionError::Denied)?;
        let source = source.ok_or(MaterialAcquisitionError::Denied)?;
        let maximum = self.remaining.min(MAX_RAW_EVIDENCE_BYTES);
        if maximum == 0 {
            return Err(MaterialAcquisitionError::Budget);
        }
        limits.check()?;
        self.attempts = self
            .attempts
            .checked_sub(1)
            .ok_or(MaterialAcquisitionError::Attempts)?;
        let mut bytes = Vec::new();
        let mut exceeded = false;
        let streamed = source.stream(digest, role, limits, &mut |chunk| {
            limits.check()?;
            exceeded |= chunk.len() > maximum - bytes.len();
            if exceeded {
                return Err(MaterialAcquisitionError::Budget);
            }
            bytes.extend_from_slice(chunk);
            Ok(())
        });
        self.remaining -= bytes.len();
        limits.check()?;
        if exceeded {
            return Err(MaterialAcquisitionError::Budget);
        }
        streamed?;
        if bytes.is_empty() || Sha256Digest::hash_content(&bytes) != digest {
            return Err(MaterialAcquisitionError::Digest);
        }
        limits.check()?;
        Ok(bytes)
    }
}

/// Independently qualified execution for an exact container runtime configuration.
pub trait ContainerExecutor {
    /// Identifies the effective, independently qualified runtime configuration.
    fn configuration_digest(&self) -> Sha256Digest;

    /// Runs the verified plan with its resource bounds and owns complete shutdown.
    fn execute(
        &self,
        plan: &ContainerPlan,
        limits: RunnerLimits,
        cancellation: &CancellationToken,
    ) -> Result<ExecutionReport, AcquisitionError>;
}

/// Operator-provided execution capability for one approved invocation.
pub enum AcquisitionBackend<'a> {
    /// Bounded local execution with an optional independent locked-program grant.
    Local {
        /// Reviewed local execution inputs.
        context: &'a LocalExecutionContext,
        /// Approved locked executable, when supported by the host.
        locked_program: Option<&'a LockedLocalProgram>,
    },
    /// An independently qualified container runtime and its exact authority.
    Container {
        /// Image, guarantees and materialized source and output roots.
        authority: &'a ContainerAuthority,
        /// Configured host executor.
        executor: &'a dyn ContainerExecutor,
        /// Host-owned cancellation token.
        cancellation: &'a CancellationToken,
    },
}

/// Failure to dispatch or execute an approved invocation.
#[derive(Debug)]
pub enum BackendExecutionError {
    /// The selected host has no matching execution capability.
    Unavailable,
    /// Container plan admission rejected the invocation.
    ContainerPlan(ContainerError),
    /// Local execution rejected or failed the invocation.
    Local(LocalExecutionError),
    /// The configured container executor failed the invocation.
    Container(AcquisitionError),
}

impl Display for BackendExecutionError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("approved acquisition backend is unavailable"),
            Self::ContainerPlan(error) => write!(f, "container admission failed: {error}"),
            Self::Local(error) => write!(f, "local execution failed: {error}"),
            Self::Container(error) => write!(f, "container execution failed: {error}"),
        }
    }
}

impl Error for BackendExecutionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Unavailable => None,
            Self::ContainerPlan(error) => Some(error),
            Self::Local(error) => Some(error),
            Self::Container(error) => Some(error),
        }
    }
}

/// Cumulative result and attachment limits for one approved acquisition batch.
pub struct AcquisitionResultBudget {
    result_bytes: usize,
    attachments: usize,
    attachment_bytes: u64,
}

impl Default for AcquisitionResultBudget {
    fn default() -> Self {
        Self::new(
            MAX_INGRESS_BATCH_BYTES,
            MAX_ATTACHMENTS,
            MAX_ATTACHMENT_BYTES,
        )
    }
}

impl AcquisitionResultBudget {
    /// Supplies batch-wide limits independently of authored runner inputs.
    #[must_use]
    pub const fn new(result_bytes: usize, attachments: usize, attachment_bytes: u64) -> Self {
        Self {
            result_bytes,
            attachments,
            attachment_bytes,
        }
    }

    /// Admits one confined result against its per-result and remaining batch limits.
    pub fn read(
        &mut self,
        file: ConfinedFile,
        expected: &EvidenceSelector,
    ) -> Result<NormalizedTestResult, Box<dyn Error>> {
        let bytes = file
            .read(MAX_RESULT_BYTES, &mut self.result_bytes)
            .map_err(|error| -> Box<dyn Error> {
                match error {
                    ConfinedReadError::TooLarge => TestResultReadError::TooLarge.into(),
                    _ => error.into(),
                }
            })?;
        let result = read_test_result_for(&bytes, expected)?;
        let remaining_attachments = self
            .attachments
            .checked_sub(result.attachments().len())
            .ok_or(TestResultReadError::AttachmentLimit)?;
        let remaining_bytes = result
            .attachments()
            .values()
            .try_fold(self.attachment_bytes, |remaining, attachment| {
                remaining.checked_sub(attachment.size())
            })
            .ok_or(TestResultReadError::AttachmentLimit)?;
        self.attachments = remaining_attachments;
        self.attachment_bytes = remaining_bytes;
        Ok(result)
    }
}

/// Dispatches an already approved runner using only the matching capability.
pub fn dispatch_acquisition(
    runner: &ResolvedRunner,
    bindings: &InvocationBindings,
    backend: AcquisitionBackend<'_>,
) -> Result<ExecutionReport, BackendExecutionError> {
    let definition = runner.definition();
    match (definition.backend(), backend) {
        (
            RunnerBackend::Local,
            AcquisitionBackend::Local {
                context,
                locked_program,
            },
        ) => {
            if !crate::host_execution::supports_native_local(definition)
                || !runner.approved_guarantees().is_empty()
            {
                return Err(BackendExecutionError::Unavailable);
            }
            match runner.program() {
                ResolvedProgram::Repository { .. } => {
                    execute_local_process(runner, bindings, context)
                }
                ResolvedProgram::Locked { .. } => execute_locked_local_process(
                    runner,
                    bindings,
                    context,
                    locked_program.ok_or(BackendExecutionError::Unavailable)?,
                ),
            }
            .map_err(BackendExecutionError::Local)
        }
        (
            RunnerBackend::Container,
            AcquisitionBackend::Container {
                authority,
                executor,
                cancellation,
            },
        ) => {
            if executor.configuration_digest() != authority.runtime_configuration_digest
                || !definition.environment().is_empty()
                || !definition.secrets().is_empty()
            {
                return Err(BackendExecutionError::Unavailable);
            }
            let plan = prepare_container_execution(runner, bindings, authority)
                .map_err(BackendExecutionError::ContainerPlan)?;
            executor
                .execute(&plan, definition.limits(), cancellation)
                .map_err(BackendExecutionError::Container)
        }
        _ => Err(BackendExecutionError::Unavailable),
    }
}

/// Identifies the exact discovery plan without executing it. The request ID is
/// allocated per invocation and remains bound by adapter response validation.
pub fn discovery_plan_digest(
    request: &AdapterRequestDto,
    authority: &AdapterExecutionAuthority,
) -> Result<Sha256Digest, AcquisitionError> {
    let mut stable = request.clone();
    stable.request_id.clear();
    let bytes = serde_json::to_vec(&(
        "eqm:discovery-acquisition:v1",
        stable,
        &authority.repository_root,
        &authority.executable,
    ))
    .map_err(|_| AcquisitionError::Failed)?;
    Ok(Sha256Digest::hash_content(&bytes))
}

/// Authorizes one bounded native adapter call using the reviewed discovery plan.
pub fn execute_discovery(
    definition: &AdapterDefinition,
    request: &AdapterRequestDto,
    authority: &AdapterExecutionAuthority,
    approval: Option<Sha256Digest>,
    offline: bool,
) -> Result<AdapterResponseDto, DiscoveryExecutionError> {
    if offline
        || !crate::host_execution::supports_local_host(std::env::consts::OS, std::env::consts::ARCH)
    {
        return Err(DiscoveryExecutionError::Unavailable);
    }
    let digest = discovery_plan_digest(request, authority)
        .map_err(|_| DiscoveryExecutionError::Unavailable)?;
    if approval != Some(digest) {
        return Err(DiscoveryExecutionError::ApprovalRequired(digest));
    }
    invoke_adapter(definition, request, authority).map_err(DiscoveryExecutionError::Adapter)
}

/// An executable discovery request was denied or failed.
#[derive(Debug)]
pub enum DiscoveryExecutionError {
    /// The exact plan requires a fresh explicit approval.
    ApprovalRequired(Sha256Digest),
    /// The native development capability is unavailable for the request.
    Unavailable,
    /// Bounded execution or result validation failed.
    Adapter(AdapterInvocationError),
}

impl Display for DiscoveryExecutionError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApprovalRequired(digest) => {
                write!(f, "discovery requires approval of plan {digest}")
            }
            Self::Unavailable => {
                f.write_str("native discovery is unavailable or cannot enforce offline execution")
            }
            Self::Adapter(error) => Display::fmt(error, f),
        }
    }
}

impl Error for DiscoveryExecutionError {}

/// Publishes validated acquisition evidence under the invocation's lifecycle.
/// Returns `None` if cancellation won before publication.
pub fn publish_acquisition_result(
    repository_root: &Path,
    bytes: &[u8],
    cancellation: &CancellationToken,
) -> Result<Option<EvidenceWriteOutcome>, EvidenceWriteError> {
    match persist_evidence_result_cancellable(repository_root, bytes, cancellation) {
        Ok(result) => Ok(Some(result)),
        Err(EvidenceWriteError::Cancelled) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Explicit request to execute one already-approved acquisition plan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AcquisitionRequest {
    /// Exact digest of the approved plan this request executes.
    pub plan_digest: Sha256Digest,
}

impl AcquisitionRequest {
    /// Creates an explicit acquisition request bound to a plan digest.
    #[must_use]
    pub const fn new(plan_digest: Sha256Digest) -> Self {
        Self { plan_digest }
    }
}

/// An explicit operator grant for one reviewed plan under an exact native policy.
/// The application receives this grant through its trusted execution boundary.
/// Repository requests and read transports supply the preview only.
#[derive(Clone, Debug)]
pub struct LocalPlanApproval {
    request: AcquisitionRequest,
    host: LocalHostPolicy,
    reviewed_native_inputs: BTreeMap<String, Sha256Digest>,
}

impl LocalPlanApproval {
    /// Records an independently approved request and the policy in force at approval.
    #[must_use]
    pub fn new(request: AcquisitionRequest, host: &LocalHostPolicy) -> Self {
        Self {
            request,
            host: host.clone(),
            reviewed_native_inputs: BTreeMap::new(),
        }
    }

    /// Attaches the operator's reviewed input boundary for an exact selection
    /// and executable in this approved plan and host policy. The operator must
    /// establish that its test inputs are confined to tracked repository files
    /// and that the program uses the generated work area only to write results.
    #[must_use]
    pub fn with_reviewed_repository_inputs(
        mut self,
        selection: &str,
        program: Sha256Digest,
    ) -> Self {
        self.reviewed_native_inputs
            .insert(selection.to_owned(), program);
        self
    }

    fn permits_shared_native_input(&self, selection: &str, program: Sha256Digest) -> bool {
        self.reviewed_native_inputs.get(selection) == Some(&program)
    }

    /// Exact plan identity contained in the independent execution grant.
    #[must_use]
    pub const fn plan_digest(&self) -> Sha256Digest {
        self.request.plan_digest
    }

    /// Requires the exact policy and a complete, freshly resolved plan.
    pub fn verify(
        &self,
        host: &LocalHostPolicy,
        candidate: &AcquisitionPreviewDto,
    ) -> Result<(), AcquisitionError> {
        if &self.host != host
            || !candidate.unresolved.is_empty()
            || candidate.invocations.is_empty()
        {
            return Err(AcquisitionError::Unauthorized);
        }
        let canonical = AcquisitionPreviewDto::new(
            candidate
                .workspace_digest
                .parse()
                .map_err(|_| AcquisitionError::Unauthorized)?,
            candidate
                .context_digest
                .parse()
                .map_err(|_| AcquisitionError::Unauthorized)?,
            candidate.invocations.clone(),
            Vec::new(),
        )
        .map_err(|_| AcquisitionError::Unauthorized)?;
        let approved = self.request.plan_digest.to_string();
        if &canonical != candidate
            || canonical.plan_digest.as_deref() != Some(approved.as_str())
            || canonical
                .invocations
                .windows(2)
                .any(|pair| pair[0].selection == pair[1].selection)
        {
            return Err(AcquisitionError::Unauthorized);
        }
        Ok(())
    }
}

/// Terminal classification of one acquisition attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcquisitionOutcome {
    /// The plan completed successfully.
    Completed,
    /// The plan failed.
    Failed,
    /// The plan was cancelled before completion.
    Cancelled,
}

/// Terminal state of an approved invocation. This records acquisition history
/// without changing the evaluation or trust of any resulting evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcquisitionTerminal {
    /// Validated result committed at this evidence digest.
    Published(Sha256Digest),
    /// Worker or orchestration failure.
    Failed,
    /// Worker deadline elapsed.
    TimedOut,
    /// Work was cancelled before publication.
    Cancelled,
    /// Worker output exceeded its configured bound.
    OutputLimitExceeded,
    /// Process exited successfully but its result could not be admitted.
    InvalidResult,
    /// An earlier batch failure prevented this admitted selection from running.
    Skipped,
}

/// Plan and campaign identity for a single independently tracked worker run.
pub struct AcquisitionRunKey<'a> {
    /// Exact recorded plan identity.
    pub plan: &'a PlanId,
    /// Digest of the approved plan.
    pub plan_digest: Sha256Digest,
    /// Exact campaign containing the run.
    pub campaign: &'a CampaignId,
    /// Exact run within that campaign.
    pub run: &'a RunId,
}

/// One durable event in the lifecycle of an approved local invocation.
pub enum AcquisitionEvent<'a> {
    /// The worker was admitted for the exact expected selection.
    Started {
        /// Binding and specification coordinate.
        selection: &'a str,
        /// Cases named by the plan before execution.
        expected_cases: &'a [String],
    },
    /// Binds a proposed result digest before attempting publication.
    Publication(Sha256Digest),
    /// The worker and its result reached a terminal disposition.
    Terminal(AcquisitionTerminal),
}

/// Records an acquisition event in the workspace's native development index.
/// Storage errors remain explicit, including a required older-index migration.
pub fn record_acquisition_event(
    repository: &Path,
    key: &AcquisitionRunKey<'_>,
    event: AcquisitionEvent<'_>,
) -> Result<(), Box<dyn Error>> {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        use crate::storage::sqlite::StoreEvidenceIndex;
        use crate::storage::{StoreLocation, initialize_store_roots};

        let store = initialize_store_roots(StoreLocation::Development { repository })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        match event {
            AcquisitionEvent::Started {
                selection,
                expected_cases,
            } => {
                index.record_acquisition_start(key, selection, expected_cases)?;
            }
            AcquisitionEvent::Publication(digest) => {
                index.record_acquisition_publication(key, digest)?
            }
            AcquisitionEvent::Terminal(terminal) => {
                index.record_acquisition_terminal(key, terminal)?
            }
        }
        Ok(())
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        let _ = (repository, key, event);
        Err("native acquisition history is unavailable".into())
    }
}

impl AcquisitionTerminal {
    /// Coarse lifecycle state used by existing campaign history readers.
    #[must_use]
    pub const fn outcome(self) -> AcquisitionOutcome {
        match self {
            Self::Published(_) => AcquisitionOutcome::Completed,
            Self::Cancelled => AcquisitionOutcome::Cancelled,
            Self::Failed
            | Self::TimedOut
            | Self::OutputLimitExceeded
            | Self::InvalidResult
            | Self::Skipped => AcquisitionOutcome::Failed,
        }
    }
}

/// Receipt binding a terminal outcome to its exact plan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AcquisitionReceipt {
    /// Exact digest of the plan that was executed.
    pub plan_digest: Sha256Digest,
    /// Terminal outcome of the attempt.
    pub outcome: AcquisitionOutcome,
}

impl AcquisitionReceipt {
    /// Returns whether the receipt records successful completion.
    #[must_use]
    pub const fn is_completed(self) -> bool {
        matches!(self.outcome, AcquisitionOutcome::Completed)
    }
}

/// Acquisition could not be performed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcquisitionError {
    /// An executing verification request selected no worker invocations.
    EmptySelection,
    /// The verification unit filter names no workspace unit.
    UnknownUnit,
    /// The verification target filter names no workspace target.
    UnknownTarget,
    /// The selected native backend cannot provide the requested offline boundary.
    OfflineUnavailable,
    /// No executor was configured.
    MissingExecutor,
    /// The request was not authorized for execution.
    Unauthorized,
    /// The executor failed before producing a receipt.
    Failed,
    /// A receipt did not match the executed plan.
    ReceiptMismatch,
}

impl Display for AcquisitionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::EmptySelection => "verify selected no executable invocations",
            Self::UnknownUnit => "verify selected an unknown unit",
            Self::UnknownTarget => "verify selected an unknown target",
            Self::OfflineUnavailable => {
                "offline runner execution requires a network-enforced backend"
            }
            Self::MissingExecutor => "acquisition executor is not configured",
            Self::Unauthorized => "acquisition is not authorized",
            Self::Failed => "acquisition execution failed",
            Self::ReceiptMismatch => "acquisition receipt does not match the executed plan",
        };
        formatter.write_str(message)
    }
}

impl Error for AcquisitionError {}

/// Narrow executor for separately-authorized acquisition plans.
///
/// There is no default implementation and no permissive fallback. The executor
/// only runs an already-approved plan and never decides conformance.
pub trait Executor {
    /// Executes one approved plan and returns a terminal receipt.
    fn execute(&self, request: &AcquisitionRequest)
    -> Result<AcquisitionReceipt, AcquisitionError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn result_and_attachment_limits_accumulate_across_confined_workers()
    -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let result_name = Path::new("result.json");
        let result = serde_json::json!({
            "schema": eqm_protocol::TEST_RESULT_SCHEMA.to_string(),
            "selector": { "kind": "test", "framework": "cargo", "test_id": "sample", "suite": null },
            "attempts": [{ "number": 1, "outcome": "passed", "started_at": "2026-08-07T12:00:00Z", "finished_at": "2026-08-07T12:00:01Z", "message": null }],
            "counts": { "selected": 1, "passed": 1, "failed": 0, "skipped": 0, "filtered": 0, "quarantined": 0 },
            "started_at": "2026-08-07T12:00:00Z", "finished_at": "2026-08-07T12:00:01Z",
            "attachments": [{ "name": "sample.txt", "media_type": "text/plain", "digest": Sha256Digest::hash_content(b"sample").to_string(), "size": 6 }]
        });
        let bytes = serde_json::to_vec(&result)?;
        std::fs::write(root.join(result_name), &bytes)?;
        let expected = EvidenceSelector::Test {
            framework: eqm_domain::SelectorText::new("cargo")?,
            test_id: eqm_domain::SelectorText::new("sample")?,
            suite: None,
        };
        for (mut budget, denial) in [
            (
                AcquisitionResultBudget::new(bytes.len(), 2, 12),
                TestResultReadError::TooLarge,
            ),
            (
                AcquisitionResultBudget::new(2 * bytes.len(), 1, 12),
                TestResultReadError::AttachmentLimit,
            ),
            (
                AcquisitionResultBudget::new(2 * bytes.len(), 2, 6),
                TestResultReadError::AttachmentLimit,
            ),
        ] {
            assert_eq!(
                budget
                    .read(ConfinedFile::open(&root, result_name)?, &expected)?
                    .attachments()
                    .len(),
                1
            );
            let error = budget
                .read(ConfinedFile::open(&root, result_name)?, &expected)
                .err()
                .ok_or("second over-budget result was admitted")?;
            assert_eq!(error.downcast_ref::<TestResultReadError>(), Some(&denial));
        }
        Ok(())
    }
    use eqm_protocol::{MAX_SAFE_INTEGER, PlannedInvocationDto, WireUint};
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;

    #[test]
    fn exact_approval_rejects_each_changed_plan_axis() -> Result<(), Box<dyn Error>> {
        let workspace = Sha256Digest::hash_content(b"workspace");
        let context = Sha256Digest::hash_content(b"context");
        let row = json!({
            "selection": "binding.example:case",
            "target": "mac",
            "runner": "runner.example",
            "runner_revision": 1,
            "backend": "local",
            "executable": "bin/runner",
            "executable_digest": Sha256Digest::hash_content(b"program").to_string(),
            "cwd": "app",
            "argv": [{"kind": "literal", "value": "check"}],
            "selector": {"kind": "test", "framework": "fixture", "suite": null, "test_id": "case"},
            "expected_cases": ["case"],
            "environment": {},
            "secret_references": {},
            "requested_guarantees": [],
            "enforced_guarantees": [],
            "ambient_access_requires_approval": true,
            "timeout_ms": 30000,
            "max_output_bytes": 1024,
            "max_concurrency": 1,
            "result_path": ".eqm/work/example/case/result.json"
        });
        let invocation: PlannedInvocationDto = serde_json::from_value(row.clone())?;
        let preview =
            AcquisitionPreviewDto::new(workspace, context, vec![invocation.clone()], Vec::new())?;
        let request = AcquisitionRequest::new(
            preview
                .plan_digest
                .as_deref()
                .ok_or("fixture fingerprint")?
                .parse()?,
        );
        let host = LocalHostPolicy {
            protection: crate::host_execution::WorkerProtection::Development,
            development_git: PathBuf::from("/usr/bin/git"),
            workspace: PathBuf::from("/fixture"),
            targets: BTreeSet::new(),
            runners: BTreeMap::new(),
            environment: BTreeSet::new(),
            secret_references: BTreeMap::new(),
            trusted_path: None,
            allow_ambient_user_access: true,
            allow_ambient_network: true,
        };
        let approval = LocalPlanApproval::new(request, &host);
        approval.verify(&host, &preview)?;

        let mut rewritten = serde_json::to_value(&preview)?;
        for (field, replacement) in [
            ("selection", json!("other:case")),
            ("target", json!("other")),
            ("runner", json!("runner.other")),
            ("runner_revision", json!(2)),
            ("backend", json!("container")),
            ("executable", json!("bin/other")),
            (
                "executable_digest",
                json!(Sha256Digest::hash_content(b"other").to_string()),
            ),
            ("cwd", json!("app/other")),
            ("argv", json!([{"kind": "literal", "value": "other"}])),
            (
                "selector",
                json!({"kind": "test", "framework": "fixture", "suite": null, "test_id": "other"}),
            ),
            ("expected_cases", json!(["other"])),
            ("environment", json!({"PATH": {"kind": "trusted_path"}})),
            ("secret_references", json!({"TOKEN": "secret://fake/test"})),
            ("requested_guarantees", json!(["network_denied"])),
            ("enforced_guarantees", json!(["isolated_process"])),
            ("ambient_access_requires_approval", json!(false)),
            ("timeout_ms", json!(30001)),
            ("max_output_bytes", json!(1025)),
            ("max_concurrency", json!(2)),
            ("result_path", json!(".eqm/work/other/result.json")),
        ] {
            rewritten["invocations"][0][field] = replacement;
            let edited: AcquisitionPreviewDto = serde_json::from_value(rewritten.clone())?;
            assert_eq!(
                approval.verify(&host, &edited),
                Err(AcquisitionError::Unauthorized),
                "{field}"
            );
            let rehashed =
                AcquisitionPreviewDto::new(workspace, context, edited.invocations, Vec::new())?;
            assert_eq!(
                approval.verify(&host, &rehashed),
                Err(AcquisitionError::Unauthorized),
                "{field}"
            );
            rewritten["invocations"][0][field] = row.get(field).cloned().unwrap_or(Value::Null);
        }
        for (graph, selection) in [(context, context), (workspace, workspace)] {
            let altered =
                AcquisitionPreviewDto::new(graph, selection, vec![invocation.clone()], Vec::new())?;
            assert_eq!(
                approval.verify(&host, &altered),
                Err(AcquisitionError::Unauthorized)
            );
        }
        let mut different_host = host.clone();
        different_host.workspace.push("other");
        assert_eq!(
            approval.verify(&different_host, &preview),
            Err(AcquisitionError::Unauthorized)
        );
        let mut wide = invocation;
        wide.max_output_bytes = WireUint::new(MAX_SAFE_INTEGER + 1);
        let wide_preview =
            AcquisitionPreviewDto::new(workspace, context, vec![wide.clone()], Vec::new())?;
        let wide_request = AcquisitionRequest::new(
            wide_preview
                .plan_digest
                .as_deref()
                .ok_or("wide fixture fingerprint")?
                .parse()?,
        );
        let wide_approval = LocalPlanApproval::new(wide_request, &host);
        wide_approval.verify(&host, &wide_preview)?;
        wide.max_output_bytes = WireUint::new(MAX_SAFE_INTEGER + 2);
        let adjacent = AcquisitionPreviewDto::new(workspace, context, vec![wide], Vec::new())?;
        assert_eq!(
            wide_approval.verify(&host, &adjacent),
            Err(AcquisitionError::Unauthorized)
        );
        Ok(())
    }
}
