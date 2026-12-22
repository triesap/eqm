//! Command orchestration over one prepared session.

pub mod affected;
pub mod attest;
pub mod check;
pub mod context;
pub mod diff;
pub mod discover;
pub mod doctor;
pub mod evaluation;
pub mod explain;
pub mod fmt;
pub mod init_new;
pub mod locate;
pub mod lock;
pub mod matrix;
pub mod mcp;
pub mod obligations;
pub mod reconcile;
pub mod release_check;
pub mod show;
pub mod validate;
pub mod verify;

use crate::cli::{CommandName, ParsedCli};
use crate::renderer::OutputPayload;
use eqm_domain::{
    Diagnostic, DiagnosticBuildError, DiagnosticCode, RepoPath, Severity, SourceLocation,
    SourceName, SourcePosition,
};
use eqm_protocol::SourceLocationDto;
use eqm_runner::CancellationToken;
use std::error::Error;
use std::path::Path;

/// Executes one parsed non-MCP command through the production dispatcher.
#[cfg(test)]
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    execute_cancellable(parsed, start, &CancellationToken::default())
}

/// Executes one parsed non-MCP command under the CLI lifecycle.
pub fn execute_cancellable(
    parsed: ParsedCli,
    start: &Path,
    cancellation: &CancellationToken,
) -> Result<CommandExecution, Box<dyn Error>> {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        execute_cancellable_with_signer(parsed, start, cancellation, None)
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        execute_dispatch(parsed, start, cancellation, attest::execute)
    }
}

/// Executes a parsed command with an explicitly supplied attestation capability.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(crate) fn execute_cancellable_with_signer(
    parsed: ParsedCli,
    start: &Path,
    cancellation: &CancellationToken,
    authority: Option<&eqm_application::trust::decision_signing::AttestationSigningAuthority<'_>>,
) -> Result<CommandExecution, Box<dyn Error>> {
    execute_dispatch(parsed, start, cancellation, |parsed, start| {
        attest::execute_with_signer(parsed, start, cancellation, authority)
    })
}

fn execute_dispatch(
    parsed: ParsedCli,
    start: &Path,
    cancellation: &CancellationToken,
    attest_command: impl FnOnce(ParsedCli, &Path) -> Result<CommandExecution, Box<dyn Error>>,
) -> Result<CommandExecution, Box<dyn Error>> {
    crate::cli::validate_format(parsed.command.name, parsed.global.format)?;
    match parsed.command.name {
        CommandName::Init => init_new::init(parsed, start),
        CommandName::New => init_new::new(parsed, start),
        CommandName::Fmt => fmt::execute(parsed, start),
        CommandName::Validate => validate::execute(parsed, start),
        CommandName::Check => check::execute(parsed, start),
        CommandName::Show => show::execute(parsed, start),
        CommandName::Locate => locate::execute(parsed, start),
        CommandName::Context => context::execute(parsed, start),
        CommandName::Matrix => matrix::execute(parsed, start),
        CommandName::Obligations => obligations::execute(parsed, start),
        CommandName::Diff => diff::execute(parsed, start),
        CommandName::Affected => affected::execute(parsed, start),
        CommandName::Discover => discover::execute_cancellable(parsed, start, cancellation),
        CommandName::Reconcile => reconcile::execute(parsed, start),
        CommandName::Verify => verify::execute_cancellable(parsed, start, cancellation),
        CommandName::Attest => attest_command(parsed, start),
        CommandName::ReleaseCheck => release_check::execute(parsed, start),
        CommandName::Explain => explain::execute_workspace(parsed, start),
        CommandName::Doctor => doctor::execute(parsed, start),
        CommandName::LockUpdate => lock::execute(parsed, start),
        CommandName::McpServe => Err("MCP serve requires the stdio dispatcher".into()),
    }
}

const ACQUISITION_CANCELLED_EXIT: u8 = 130;

fn acquisition_cancelled() -> Result<Diagnostic, Box<dyn Error>> {
    Ok(Diagnostic::new(
        DiagnosticCode::from_number(701).ok_or("diagnostic code")?,
        Severity::Error,
        "acquisition cancelled".to_owned(),
        None,
        Vec::new(),
        None,
    )?)
}

fn source_location(path: &RepoPath) -> Result<SourceLocationDto, DiagnosticBuildError> {
    let position = SourcePosition::new(1, 1)?;
    let location = SourceLocation::new(SourceName::new(path.as_str())?, position, position)?;
    Ok(SourceLocationDto::from_domain(&location))
}

/// Renderable command result plus stable exit category.
pub struct CommandExecution {
    /// Semantic output representations.
    pub payload: OutputPayload,
    /// Stable process exit code.
    pub exit_code: u8,
}
