//! Safe command failures and machine-output delivery.

use crate::cli::{CommandName, OutputFormat, UsageError};
use crate::commands::CommandExecution;
use crate::commands::attest::ArchiveSelectionError;
use crate::renderer::{self, OutputPayload, PreparedOutput, RenderError, StderrReporter};
use eqm_application::acquisition::{
    AcquisitionError, BackendExecutionError, VerificationBatchError, VerificationReceiptPending,
    VerificationWorkerError,
};
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
use eqm_application::attestation::DecisionAttestationError;
use eqm_application::host_execution::HostExecutionError;
use eqm_application::storage::StoreRootError;
use eqm_application::{AuthorityError, SessionError};
use eqm_domain::Sha256Digest;
use eqm_manifest::LoadError;
use eqm_protocol::{
    COMMAND_FAILURE_SCHEMA_V2, CanonicalSet, CommandFailureCode, CommandFailureOutcomeV2,
    CommandFailureReportV2Dto, CommandFailureSchemaV2, CommandFailureV2Dto, CommandIdentity,
    ObligationQueryErrorCode, ToolVersionDto, VERIFICATION_RESULT_SCHEMA_V2,
};
use eqm_runner::{EvidenceWriteError, ExecutionOutcome, LocalExecutionError, TestResultReadError};
use std::error::Error;
use std::io::Write;

use CommandFailureCode::*;

pub(crate) fn usage_failure(command: CommandName) -> CommandFailureReportV2Dto {
    failure(command, InvalidRequest, crate::cli::USAGE_EXIT, None)
}

pub(crate) fn unavailable(command: CommandName) -> CommandFailureReportV2Dto {
    failure(command, UnavailableCapability, 6, None)
}

pub(crate) fn invalid_output(command: CommandName) -> CommandFailureReportV2Dto {
    failure(command, OutputFailed, 6, None)
}

fn failure(
    command: CommandName,
    code: CommandFailureCode,
    exit_code: u8,
    source: Option<String>,
) -> CommandFailureReportV2Dto {
    CommandFailureReportV2Dto {
        schema: CommandFailureSchemaV2,
        tool_version: ToolVersionDto,
        command: identity(command),
        outcome: CommandFailureOutcomeV2::Error,
        error: CommandFailureV2Dto {
            code,
            exit_code,
            message: code.safe_message().into(),
            source,
            committed_evidence: CanonicalSet::empty(),
        },
    }
}

fn identity(command: CommandName) -> CommandIdentity {
    use CommandName::*;
    match command {
        Init => CommandIdentity::Init,
        New => CommandIdentity::New,
        Fmt => CommandIdentity::Fmt,
        Validate => CommandIdentity::Validate,
        Check => CommandIdentity::Check,
        Show => CommandIdentity::Show,
        Locate => CommandIdentity::Locate,
        Context => CommandIdentity::Context,
        Matrix => CommandIdentity::Matrix,
        Obligations => CommandIdentity::Obligations,
        Diff => CommandIdentity::Diff,
        Affected => CommandIdentity::Affected,
        Discover => CommandIdentity::Discover,
        Reconcile => CommandIdentity::Reconcile,
        Verify => CommandIdentity::Verify,
        Attest => CommandIdentity::Attest,
        ReleaseCheck => CommandIdentity::ReleaseCheck,
        Explain => CommandIdentity::Explain,
        Doctor => CommandIdentity::Doctor,
        LockUpdate => CommandIdentity::LockUpdate,
        McpServe => CommandIdentity::McpServe,
    }
}

fn causes<'a>(error: &'a (dyn Error + 'static)) -> impl Iterator<Item = &'a (dyn Error + 'static)> {
    let mut current = Some(error);
    std::iter::from_fn(move || {
        let cause = current?;
        current = cause.source();
        Some(cause)
    })
    .take(16)
}

pub(crate) fn execution_failure(
    command: CommandName,
    error: &(dyn Error + 'static),
) -> CommandFailureReportV2Dto {
    let code = causes(error).find_map(classify).unwrap_or(InternalFailure);
    let exit = match (code, command) {
        _ if error.is::<UsageError>() || error.is::<ArchiveSelectionError>() => {
            crate::cli::USAGE_EXIT
        }
        (Cancelled, _) => 130,
        (_, CommandName::Verify) => 5,
        (_, CommandName::Attest | CommandName::ReleaseCheck) => 7,
        _ => 6,
    };
    let source = causes(error).find_map(|cause| {
        let manifest = cause.downcast_ref::<LoadError>()?;
        crate::session::manifest_error_source(manifest).map(|path| path.to_string())
    });
    let mut report = failure(command, code, exit, source);
    if let Some(selection) = error.downcast_ref::<ArchiveSelectionError>() {
        report.error.message = selection.to_string();
    }
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    if let Some(message) =
        causes(error).find_map(
            |cause| match cause.downcast_ref::<DecisionAttestationError>()? {
                DecisionAttestationError::MissingDecision => {
                    Some("The exact stored decision is unavailable.")
                }
                DecisionAttestationError::NoArtifact => {
                    Some("The stored decision has no available subject artifacts.")
                }
                _ => None,
            },
        )
    {
        report.error.message = message.into();
    }
    if let Some(admission) =
        causes(error).find_map(|cause| cause.downcast_ref::<AcquisitionError>())
    {
        report.error.message = admission.to_string();
    }
    let mut committed = causes(error)
        .find_map(|cause| cause.downcast_ref::<VerificationBatchError>())
        .map(|batch| {
            batch
                .committed_evidence()
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
        })
        .unwrap_or_default();
    if let Some(pending) =
        causes(error).find_map(|cause| cause.downcast_ref::<VerificationReceiptPending>())
    {
        committed.insert(pending.evidence_digest());
        report.error.message =
            "Evidence was published and retained. Its terminal receipt could not be recorded."
                .into();
    }
    report.error.committed_evidence = CanonicalSet::from_members(
        committed
            .into_iter()
            .map(|digest| digest.to_string())
            .collect(),
    )
    .unwrap_or_else(|_| CanonicalSet::empty());
    report
}

fn classify(error: &(dyn Error + 'static)) -> Option<CommandFailureCode> {
    if error.is::<UsageError>() || error.is::<ArchiveSelectionError>() {
        return Some(InvalidRequest);
    }
    if error.is::<eqm_application::query::DevelopmentQueryInputError>() {
        return Some(InvalidRequest);
    }
    if let Some(error) = error.downcast_ref::<eqm_application::query::DevelopmentDecisionError>() {
        return Some(error.failure_code());
    }
    if let Some(error) = error.downcast_ref::<eqm_application::StructurePreparationError>() {
        return Some(error.failure_code());
    }
    if let Some(error) = error.downcast_ref::<eqm_application::source::SourceProvenanceError>() {
        use eqm_application::source::SourceProvenanceError;
        return Some(match error {
            SourceProvenanceError::GitOutputLimit | SourceProvenanceError::NestedLimit => {
                ResourceLimit
            }
            SourceProvenanceError::GitUnavailable => UnavailableCapability,
            SourceProvenanceError::GitFailed | SourceProvenanceError::NestedUnavailable => {
                UnavailableWorkspace
            }
            _ => InvalidAuthority,
        });
    }
    if let Some(error) = error.downcast_ref::<SessionError>() {
        return match error {
            SessionError::ConfigPath(_) => Some(InvalidRequest),
            SessionError::Clock(_) => Some(UnavailableCapability),
            SessionError::Load(_) => None,
            SessionError::ExpansionBudget
            | SessionError::FragmentByteBudget
            | SessionError::ProfileBudget => Some(ResourceLimit),
            _ => Some(InvalidAuthority),
        };
    }
    if let Some(error) = error.downcast_ref::<LoadError>() {
        return Some(match crate::commands::obligations::load_error_code(error) {
            ObligationQueryErrorCode::InvalidRequest => InvalidRequest,
            ObligationQueryErrorCode::InvalidAuthority => InvalidAuthority,
            ObligationQueryErrorCode::UnavailableWorkspace => UnavailableWorkspace,
            ObligationQueryErrorCode::ResourceLimit => ResourceLimit,
            ObligationQueryErrorCode::InternalFailure => InternalFailure,
        });
    }
    if let Some(error) = error.downcast_ref::<AcquisitionError>() {
        return Some(match error {
            AcquisitionError::EmptySelection
            | AcquisitionError::UnknownUnit
            | AcquisitionError::UnknownTarget => InvalidRequest,
            AcquisitionError::Unauthorized => InvalidAuthority,
            AcquisitionError::MissingExecutor | AcquisitionError::OfflineUnavailable => {
                UnavailableCapability
            }
            AcquisitionError::Failed | AcquisitionError::ReceiptMismatch => AcquisitionFailed,
        });
    }
    if let Some(error) = error.downcast_ref::<HostExecutionError>() {
        return Some(match error {
            HostExecutionError::UnavailableBackend
            | HostExecutionError::IsolationUnavailable
            | HostExecutionError::SecretProviderUnavailable
            | HostExecutionError::SecretUnavailable => UnavailableCapability,
            _ => InvalidAuthority,
        });
    }
    if let Some(error) = error.downcast_ref::<AuthorityError>() {
        return Some(match error {
            AuthorityError::MissingProvider
            | AuthorityError::Unavailable
            | AuthorityError::EvaluatorUnavailable => UnavailableCapability,
            AuthorityError::Invalid | AuthorityError::EvaluatorMismatch => InvalidAuthority,
        });
    }
    if matches!(
        error.downcast_ref::<eqm_application::ProtectedPreparationError>(),
        Some(
            eqm_application::ProtectedPreparationError::ProtectedClaimsRequired
                | eqm_application::ProtectedPreparationError::CandidateSubjectMismatch
                | eqm_application::ProtectedPreparationError::CandidateMismatch
                | eqm_application::ProtectedPreparationError::CandidateScopeMismatch
                | eqm_application::ProtectedPreparationError::CandidateSelectionMismatch
        )
    ) {
        return Some(InvalidAuthority);
    }
    if error.is::<eqm_application::CapabilityError>() || error.is::<eqm_application::ClockError>() {
        return Some(UnavailableCapability);
    }
    if error.is::<eqm_application::SelectionPreparationError>() {
        return Some(InvalidAuthority);
    }
    if let Some(error) = error.downcast_ref::<eqm_application::trust::VerificationError>() {
        use eqm_application::trust::VerificationError;
        return Some(match error {
            VerificationError::MissingVerifier | VerificationError::Unavailable => {
                UnavailableCapability
            }
            _ => VerificationRejected,
        });
    }
    if error.is::<eqm_application::trust::VerificationBindingDigestError>() {
        return Some(VerificationRejected);
    }
    if matches!(
        error.downcast_ref::<BackendExecutionError>(),
        Some(BackendExecutionError::Unavailable)
    ) {
        return Some(UnavailableCapability);
    }
    if let Some(error) = error.downcast_ref::<VerificationWorkerError>() {
        return Some(match error.outcome() {
            ExecutionOutcome::OutputLimitExceeded => ResourceLimit,
            ExecutionOutcome::Cancelled => Cancelled,
            _ => AcquisitionFailed,
        });
    }
    if let Some(error) = error.downcast_ref::<LocalExecutionError>() {
        return Some(match error {
            LocalExecutionError::ProgramDigestMismatch
            | LocalExecutionError::SecretMismatch
            | LocalExecutionError::PathEscape => InvalidAuthority,
            LocalExecutionError::WrongBackend | LocalExecutionError::ProgramUnavailable => {
                UnavailableCapability
            }
            _ => AcquisitionFailed,
        });
    }
    if let Some(error) = error.downcast_ref::<TestResultReadError>() {
        return Some(match error {
            TestResultReadError::TooLarge | TestResultReadError::AttachmentLimit => ResourceLimit,
            _ => MalformedEvidence,
        });
    }
    if error.is::<eqm_runner::OutputRedactionError>() {
        return Some(MalformedEvidence);
    }
    if matches!(
        error.downcast_ref::<eqm_protocol::ReportBuildError>(),
        Some(eqm_protocol::ReportBuildError::LimitExceeded)
    ) {
        return Some(ResourceLimit);
    }
    if let Some(error) = error.downcast_ref::<EvidenceWriteError>() {
        return Some(match error {
            EvidenceWriteError::TooLarge => ResourceLimit,
            EvidenceWriteError::Cancelled => Cancelled,
            EvidenceWriteError::Protocol(_)
            | EvidenceWriteError::InvalidDigest
            | EvidenceWriteError::DigestMismatch => MalformedEvidence,
            _ => StorageFailure,
        });
    }
    if matches!(
        error.downcast_ref::<eqm_protocol::BoundedJsonError>(),
        Some(eqm_protocol::BoundedJsonError::LimitExceeded)
    ) {
        return Some(ResourceLimit);
    }
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    if let Some(error) = error.downcast_ref::<DecisionAttestationError>() {
        use eqm_application::storage::sqlite::DecisionArchiveError;
        return Some(match error {
            DecisionAttestationError::MissingDecision | DecisionAttestationError::NoArtifact => {
                UnavailableWorkspace
            }
            DecisionAttestationError::Archive(DecisionArchiveError::Limit) => ResourceLimit,
            DecisionAttestationError::Store(_)
            | DecisionAttestationError::Index(_)
            | DecisionAttestationError::Archive(_) => StorageFailure,
            _ => InternalFailure,
        });
    }
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    if let Some(error) =
        error.downcast_ref::<eqm_application::trust::decision_signing::DecisionSigningError>()
    {
        use eqm_application::trust::decision_signing::DecisionSigningError;
        return match error {
            DecisionSigningError::Cancelled => Some(Cancelled),
            DecisionSigningError::OfflineUnsupported => Some(UnavailableCapability),
            DecisionSigningError::MissingArchive => Some(UnavailableWorkspace),
            DecisionSigningError::Limit => Some(ResourceLimit),
            _ => None,
        };
    }
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    if let Some(error) =
        error.downcast_ref::<eqm_application::storage::sqlite::CampaignHistoryError>()
    {
        return Some(match error {
            eqm_application::storage::sqlite::CampaignHistoryError::LimitExceeded => ResourceLimit,
            _ => StorageFailure,
        });
    }
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    if error.is::<eqm_application::storage::sqlite::IndexPublicationError>() {
        return Some(StorageFailure);
    }
    if error.is::<StoreRootError>() || error.is::<VerificationReceiptPending>() {
        return Some(StorageFailure);
    }
    None
}

fn failure_payload(report: &CommandFailureReportV2Dto) -> Result<OutputPayload, Box<dyn Error>> {
    let json: serde_json::Value = serde_json::from_slice(&report.to_json()?)?;
    let mut human = report.error.message.clone();
    if let Some(source) = &report.error.source {
        human.push_str(&format!("\nSource {source}"));
    }
    if !report.error.committed_evidence.is_empty() {
        human.push_str("\nCommitted evidence");
        for digest in report.error.committed_evidence.iter() {
            human.push('\n');
            human.push_str(digest);
        }
    }
    let sarif = serde_json::to_value(eqm_protocol::SarifLogDto::from_command_failure(
        report.error.code,
        report.error.exit_code,
        human.clone(),
    ))?;
    let markdown = Some(format!("## Command failed\n\n{human}"));
    Ok(OutputPayload {
        human,
        json,
        sarif: Some(sarif),
        markdown,
    })
}

fn recoverable_publications(payload: &OutputPayload) -> CanonicalSet<String> {
    if payload.json["schema"].as_str() != Some(VERIFICATION_RESULT_SCHEMA_V2.to_string().as_str())
        && payload.json["schema"].as_str() != Some(COMMAND_FAILURE_SCHEMA_V2.to_string().as_str())
    {
        return CanonicalSet::empty();
    }
    let path = if payload.json["outcome"] == "error" {
        &payload.json["error"]["committed_evidence"]
    } else {
        &payload.json["result"]["evidence_results"]
    };
    let digests = path
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .filter(|value| value.parse::<Sha256Digest>().is_ok())
        .take(1024)
        .map(ToOwned::to_owned)
        .collect();
    CanonicalSet::from_members(digests).unwrap_or_else(|_| CanonicalSet::empty())
}

pub(crate) fn finish_command(
    command: CommandName,
    format: OutputFormat,
    execution: CommandExecution,
    output: Option<&PreparedOutput>,
    stdout: &mut dyn Write,
    reporter: &mut StderrReporter<'_>,
) -> u8 {
    let rendered = renderer::render(&execution.payload, format);
    let stdout_can_report = rendered.is_err() || output.is_some();
    let delivery = rendered.and_then(|document| {
        debug_assert_eq!(document.is_machine(), format != OutputFormat::Human);
        renderer::deliver(&document, output, stdout)
    });
    if let Err(error) = delivery {
        let code = if matches!(error, RenderError::LimitExceeded) {
            ResourceLimit
        } else {
            OutputFailed
        };
        let mut report = failure(command, code, 6, None);
        report.error.committed_evidence = recoverable_publications(&execution.payload);
        if !report.error.committed_evidence.is_empty() {
            report.error.message = "Result delivery failed after evidence publication. The evidence remains in the workspace.".into();
        }
        report_failure(&report, format, None, stdout_can_report, stdout, reporter);
        return 6;
    }
    execution.exit_code
}

pub(crate) fn report_failure(
    report: &CommandFailureReportV2Dto,
    format: OutputFormat,
    output: Option<&PreparedOutput>,
    stdout_available: bool,
    stdout: &mut dyn Write,
    reporter: &mut StderrReporter<'_>,
) {
    if format == OutputFormat::Human {
        if let Ok(payload) = failure_payload(report) {
            let _ = reporter.log(&payload.human);
        }
        return;
    }
    let document = failure_payload(report)
        .ok()
        .and_then(|payload| renderer::render(&payload, format).ok());
    if let Some(document) = document {
        if stdout_available
            && (renderer::deliver(&document, output, stdout).is_ok()
                || output.is_some() && renderer::deliver(&document, None, stdout).is_ok())
        {
            return;
        }
        let _ = reporter.machine_failure(&document);
    }
}

#[cfg(all(
    test,
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )
))]
mod tests {
    use super::*;

    #[test]
    fn unavailable_attestation_inputs_report_specific_public_messages() -> Result<(), Box<dyn Error>>
    {
        for (error, message) in [
            (
                DecisionAttestationError::MissingDecision,
                "The exact stored decision is unavailable.",
            ),
            (
                DecisionAttestationError::NoArtifact,
                "The stored decision has no available subject artifacts.",
            ),
        ] {
            let report = execution_failure(CommandName::Attest, &error);
            let json: serde_json::Value = serde_json::from_slice(&report.to_json()?)?;
            assert_eq!(json["command"], "attest");
            assert_eq!(json["error"]["code"], "unavailable_workspace");
            assert_eq!(json["error"]["exit_code"], 7);
            assert_eq!(json["error"]["message"], message);
        }
        Ok(())
    }
}
