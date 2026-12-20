//! Approved runner and adapter execution boundaries for EquivalenceMatrix.

#![forbid(unsafe_code)]

mod adapter;
mod ci;
mod container;
mod execution;
mod identity;
mod inventory;
mod normalized;
mod persistence;
mod process;
mod reconciliation;
mod redaction;
mod resolution;
mod scheduling;
mod substitution;
mod worker_roots;

pub use adapter::{
    AdapterExecutionAuthority, AdapterInvocationError, MAX_ADAPTER_EXECUTABLE_BYTES, invoke_adapter,
};
pub use ci::{
    CiDelegatedCandidate, CiImportAuthority, CiImportError, CiSignature,
    prepare_ci_delegated_result,
};
pub use container::{
    ContainerAuthority, ContainerError, ContainerPlan, prepare_container_execution,
};
pub use execution::{
    CancellationToken, ExecutionOutcome, ExecutionReport, LocalExecutionContext,
    LocalExecutionError, LockedLocalProgram, execute_local_process, execute_locked_local_process,
};
pub use inventory::{
    InventoryObservation, InventoryValidationError, validate_inventory_claim,
    validate_inventory_response,
};
pub use normalized::{
    MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS, MAX_RESULT_BYTES, NormalizedTestResult,
    TestResultReadError, read_test_result, read_test_result_for,
};
pub use persistence::{
    EvidenceWriteError, EvidenceWriteOutcome, persist_evidence_result,
    persist_evidence_result_cancellable, read_published_result_bounded, validate_published_result,
    validate_published_result_bounded,
};
pub use reconciliation::{InventoryExposureInput, reconcile_inventory_exposure};
pub use redaction::{OutputRedaction, OutputRedactionError};
pub use resolution::{
    ResolvedProgram, ResolvedRunner, RunnerResolutionAuthority, RunnerResolutionError,
    observed_local_runner_identity, resolve_runner,
};
pub use scheduling::{AcquisitionScheduler, ScheduleError, ScheduledJob, ScheduledOutcome};
pub use substitution::{InvocationBindings, SubstitutionError, substitute_argv};
pub use worker_roots::{
    VerifiedWorkerRoots, WorkerRootAuthority, WorkerRootError, capture_worker_source_digest,
};
