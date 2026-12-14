//! Independent host policy for admitting local execution requests.

use eqm_domain::{
    EnvironmentName, EnvironmentSource, RepoPath, RunnerBackend, RunnerDefinition, RunnerId,
    RunnerProgram, WorkingDirectoryTemplate,
};
use eqm_runner::{
    ResolvedRunner, RunnerResolutionAuthority, RunnerResolutionError, resolve_runner,
};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::path::{Path, PathBuf};

pub(crate) fn supports_native_local(definition: &RunnerDefinition) -> bool {
    cfg!(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )) && matches!(definition.backend(), RunnerBackend::Local)
        && definition.guarantees().is_empty()
}

pub(crate) fn native_environment_source_allowed(
    name: &EnvironmentName,
    source: &EnvironmentSource,
) -> bool {
    name.as_str() != "PATH" || matches!(source, EnvironmentSource::TrustedPath)
}

/// Independently selected protection level for a worker launch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkerProtection {
    /// Ordinary native development with ambient OS permissions and network access.
    Development,
    /// Verified immutable input and isolated write access are mandatory.
    Isolated,
}

/// Operator-supplied scope for the native local-process backend.
///
/// This boundary admits ordinary local processes using the current user's OS
/// permissions and network access. An isolation guarantee must come from a
/// backend that can actually enforce it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalHostPolicy {
    /// Exact protection level authorized for the execution request.
    pub protection: WorkerProtection,
    /// Exact Git executable independently authorized for development provenance.
    pub development_git: PathBuf,
    /// Exact canonical workspace authorized by the operator.
    pub workspace: PathBuf,
    /// Exact repository-relative target roots authorized for execution.
    pub targets: BTreeSet<RepoPath>,
    /// Independent runner revisions, program digests, and resource ceilings.
    pub runners: BTreeMap<RunnerId, RunnerResolutionAuthority>,
    /// Names that the operator permits the request to populate.
    pub environment: BTreeSet<EnvironmentName>,
    /// Fixed native search path, used only on explicit request.
    pub trusted_path: Option<Box<str>>,
    /// Authorization for the worker to inherit ordinary OS permissions.
    pub allow_ambient_user_access: bool,
    /// Authorization for the worker's ambient network access.
    pub allow_ambient_network: bool,
}

impl LocalHostPolicy {
    /// Resolves one authorized runner and target before staging or spawning.
    pub fn resolve(
        &self,
        workspace: &Path,
        target: &RepoPath,
        definition: &RunnerDefinition,
    ) -> Result<(ResolvedRunner, PathBuf), HostExecutionError> {
        if !supports_native_local(definition) {
            return Err(HostExecutionError::UnavailableBackend);
        }
        if self.protection != WorkerProtection::Development {
            return Err(HostExecutionError::IsolationUnavailable);
        }
        if !self.allow_ambient_user_access || !self.allow_ambient_network {
            return Err(HostExecutionError::AmbientAccessDenied);
        }
        if !definition.secrets().is_empty() {
            return Err(HostExecutionError::SecretProviderUnavailable);
        }
        if definition.environment().iter().any(|(name, binding)| {
            let trusted_path_available =
                !matches!(binding.source(), EnvironmentSource::TrustedPath)
                    || self.trusted_path.as_ref().is_some_and(|path| {
                        std::env::split_paths(path.as_ref()).all(|entry| entry.is_absolute())
                    });
            !self.environment.contains(name)
                || !native_environment_source_allowed(name, binding.source())
                || !trusted_path_available
        }) {
            return Err(HostExecutionError::EnvironmentDenied);
        }
        let canonical = workspace
            .canonicalize()
            .map_err(|_| HostExecutionError::PathDenied)?;
        if canonical != self.workspace || !canonical.is_dir() {
            return Err(HostExecutionError::PathDenied);
        }
        let target_path = self.approved_directory(&canonical, target)?;
        if let WorkingDirectoryTemplate::Repository(relative) = definition.cwd() {
            self.approved_directory(&canonical, relative)?;
        }
        let RunnerProgram::Repository(program) = definition.program() else {
            return Err(HostExecutionError::UnavailableBackend);
        };
        if reserved_worker_input(program) {
            return Err(HostExecutionError::PathDenied);
        }
        let program_path = canonical.join(program.as_str());
        if program_path.canonicalize().ok().as_ref() != Some(&program_path)
            || !program_path.is_file()
        {
            return Err(HostExecutionError::PathDenied);
        }
        let authority = self
            .runners
            .get(definition.id())
            .ok_or(HostExecutionError::MissingAuthority)?;
        if authority
            .backend_guarantees
            .get(&RunnerBackend::Local)
            .is_some_and(|guarantees| !guarantees.is_empty())
        {
            return Err(HostExecutionError::UnavailableBackend);
        }
        let runner = resolve_runner(definition, authority).map_err(HostExecutionError::Runner)?;
        Ok((runner, target_path))
    }

    fn approved_directory(
        &self,
        workspace: &Path,
        relative: &RepoPath,
    ) -> Result<PathBuf, HostExecutionError> {
        let path = workspace.join(relative.as_str());
        if !reserved_worker_input(relative)
            && self.targets.contains(relative)
            && path.canonicalize().ok().as_ref() == Some(&path)
            && path.is_dir()
        {
            Ok(path)
        } else {
            Err(HostExecutionError::PathDenied)
        }
    }
}

fn reserved_worker_input(path: &RepoPath) -> bool {
    path.as_str()
        .split('/')
        .any(|part| part.eq_ignore_ascii_case(".git") || part.eq_ignore_ascii_case(".eqm"))
}

/// Why an execution request did not receive local host admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostExecutionError {
    /// No independent host or runner authority was provided.
    MissingAuthority,
    /// The current local backend cannot provide the requested guarantees.
    UnavailableBackend,
    /// Ordinary native execution cannot isolate the worker from protected state.
    IsolationUnavailable,
    /// Ordinary process permissions or network access lack explicit approval.
    AmbientAccessDenied,
    /// A requested environment binding is outside the host policy.
    EnvironmentDenied,
    /// No approved secret provider is wired into this admission boundary.
    SecretProviderUnavailable,
    /// The workspace, executable, or target path is outside the selected scope.
    PathDenied,
    /// Exact runner identity or resource authorization rejects the request.
    Runner(RunnerResolutionError),
}

impl Display for HostExecutionError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingAuthority => {
                f.write_str("runner execution requires independent host authority")
            }
            Self::UnavailableBackend => {
                f.write_str("local execution lacks the requested backend capability")
            }
            Self::IsolationUnavailable => {
                f.write_str("local execution cannot isolate immutable worker roots")
            }
            Self::AmbientAccessDenied => {
                f.write_str("local execution requires approval of ambient user and network access")
            }
            Self::EnvironmentDenied => f.write_str("runner environment is outside host policy"),
            Self::SecretProviderUnavailable => f.write_str("runner secret provider is unavailable"),
            Self::PathDenied => {
                f.write_str("runner workspace, executable or target path is outside host policy")
            }
            Self::Runner(error) => error.fmt(f),
        }
    }
}

impl Error for HostExecutionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Runner(error) => Some(error),
            _ => None,
        }
    }
}
