//! Transport adapter over the shared application session boundary.
//!
//! Workspace loading, resolution, expansion, and canonicalization live in
//! `eqm_application::session`. This module maps CLI options into the
//! application request and reports preparation diagnostics.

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
