//! Transport adapter over the shared application session boundary.
//!
//! Workspace loading, resolution, expansion, and canonicalization live in
//! `eqm_application::session`. This module only maps CLI options into the
//! application request and adapts a prepared session to the MCP transport; it
//! never re-derives conformance or reloads the workspace.

use crate::cli::{CommandName, GlobalOptions};
use eqm_domain::{Diagnostic, DiagnosticCode, RepoPath, Severity, SourceLocation, UtcInstant};
use eqm_manifest::{ConfigError, LoadError, ParseError};
use eqm_protocol::{EvaluationModeDto, InvocationContextDto};
use std::error::Error;
use std::path::Path;

pub use eqm_application::session::{PreparedSession, SessionError};

/// CLI command envelope used to prepare one workspace session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionRequest {
    /// Parsed global options.
    pub global: GlobalOptions,
    /// Exact command identity requesting the session.
    pub command: CommandName,
    evaluation_time: Option<UtcInstant>,
}

impl SessionRequest {
    /// Captures loading inputs; the host evaluation instant is captured once at preparation.
    #[must_use]
    pub const fn new(global: GlobalOptions, command: CommandName) -> Self {
        Self {
            global,
            command,
            evaluation_time: None,
        }
    }

    /// Captures loading inputs with an explicit, already-captured evaluation instant.
    #[must_use]
    pub const fn at(
        global: GlobalOptions,
        command: CommandName,
        evaluation_time: UtcInstant,
    ) -> Self {
        Self {
            global,
            command,
            evaluation_time: Some(evaluation_time),
        }
    }

    pub(crate) const fn with_evaluation_time(mut self, instant: Option<UtcInstant>) -> Self {
        self.evaluation_time = instant;
        self
    }

    pub(crate) fn application(&self) -> Result<eqm_application::SessionRequest, SessionError> {
        let config = self
            .global
            .config
            .as_ref()
            .map(|path| RepoPath::new(path.to_string_lossy().replace('\\', "/")))
            .transpose()
            .map_err(SessionError::ConfigPath)?;
        let evaluation_time = match self.evaluation_time {
            Some(instant) => instant,
            None => eqm_application::clock::host_evaluation_time().map_err(SessionError::Clock)?,
        };
        Ok(eqm_application::SessionRequest::new(
            config,
            evaluation_time,
        ))
    }
}

/// Prepares one immutable session through the shared application boundary.
pub fn prepare(request: &SessionRequest, start: &Path) -> Result<PreparedSession, SessionError> {
    eqm_application::session::prepare(&request.application()?, start)
}

pub(crate) fn inspection_context(
    offline: bool,
    evaluated_at: UtcInstant,
) -> Result<InvocationContextDto<(), ()>, Box<dyn Error>> {
    Ok(InvocationContextDto::new(
        EvaluationModeDto::Development,
        Vec::new(),
        None,
        None,
        offline,
        evaluated_at,
    )?)
}

pub(crate) fn preparation_diagnostic(error: &SessionError) -> Result<Diagnostic, Box<dyn Error>> {
    let location = match error {
        SessionError::Load(error) => manifest_error_location(error).cloned(),
        _ => None,
    };
    Ok(Diagnostic::new(
        DiagnosticCode::from_number(100).ok_or("diagnostic code")?,
        Severity::Error,
        format!("workspace preparation failed at {error}"),
        location,
        Vec::new(),
        Some("Correct the workspace authority and rerun the command.".into()),
    )?)
}

pub(crate) fn manifest_error_source(error: &LoadError) -> Option<RepoPath> {
    match error {
        LoadError::Validation(error) => error.source().cloned(),
        LoadError::Conversion(error) => RepoPath::new(error.source()).ok(),
        other => RepoPath::new(manifest_error_location(other)?.source().as_str()).ok(),
    }
}

fn manifest_error_location(error: &LoadError) -> Option<&SourceLocation> {
    match error {
        LoadError::Config(ConfigError::Parse(ParseError::Syntax(error))) => error.location(),
        _ => None,
    }
}

/// Borrows an already finalized session through the thin MCP transport adapter.
pub fn mcp_session(
    session: &PreparedSession,
) -> Result<eqm_mcp::PreparedMcpSession<'_>, eqm_mcp::McpSessionError> {
    eqm_mcp::PreparedMcpSession::new(
        session.repository_root(),
        session.finalized(),
        session.source_map(),
        session.workspace_digest(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finalized_cli_session_is_borrowed_without_reloading_for_mcp() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let request = SessionRequest::new(Default::default(), CommandName::Validate);
        let session = prepare(&request, root)?;
        let mcp = mcp_session(&session)?;
        assert_eq!(mcp.workspace_digest(), session.workspace_digest());
        assert!(std::ptr::eq(mcp.finalized(), session.finalized()));
        assert!(std::ptr::eq(mcp.source_map(), session.source_map()));
        let resources = eqm_mcp::list_resources(&mcp);
        assert!(resources.contains(&eqm_mcp::McpResourceUri::Workspace));
        assert!(resources.contains(&eqm_mcp::McpResourceUri::Findings));
        let evaluated_at = "2026-08-08T00:00:00Z".parse()?;
        for uri in resources {
            let resource = eqm_mcp::read_resource(&mcp, &uri, evaluated_at)?;
            let payload: serde_json::Value = serde_json::from_str(&resource.text)?;
            assert_eq!(
                payload.get("schema").and_then(serde_json::Value::as_str),
                Some(
                    "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/result.schema.json"
                )
            );
        }
        Ok(())
    }
}
