//! Bounded read-only preparation of a concrete acquisition invocation.

use eqm_domain::{
    ArgumentTemplate, BindingId, EnvironmentSource, EvidenceSelector, EvidenceSpecId, RepoPath,
    RunnerDefinition, RunnerProgram, Sha256Digest, TargetId, WorkingDirectoryTemplate,
};
use eqm_protocol::{
    EvidenceSelectorDto, PlannedArgumentDto, PlannedEnvironmentDto, PlannedInvocationDto, WireUint,
};
use eqm_runner::{InvocationBindings, substitute_argv};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The maximum number of requests displayed in one complete preview.
pub const MAX_PREVIEW_INVOCATIONS: usize = 1024;

/// Typed prepared inputs for the preview. No field grants permission to execute.
pub struct AcquisitionPreviewInput<'a> {
    /// Prepared workspace root.
    pub workspace: &'a Path,
    /// Exact selection binding.
    pub binding: &'a BindingId,
    /// Exact selected evidence specification.
    pub specification: &'a EvidenceSpecId,
    /// Selected target.
    pub target: &'a TargetId,
    /// Exact repository-relative target root.
    pub target_root: &'a RepoPath,
    /// Typed selector from the selected specification.
    pub selector: &'a EvidenceSelector,
    /// Exact runner definition referenced by the selected specification.
    pub runner: &'a RunnerDefinition,
    /// The selection requires a backend that enforces network denial.
    pub offline: bool,
}

/// Why a preview could not resolve an invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcquisitionPreviewError {
    /// The executable needs a separate, already resolved locked artifact.
    UnresolvedExecutable,
    /// A selected path did not resolve to its exact workspace entry.
    UnresolvedPath,
    /// The output location aliases another path or already contains a result.
    UnavailableOutput,
    /// The exact selector or ordered arguments cannot be substituted.
    InvalidInvocation,
    /// The native platform cannot inspect the executable with bounded handles.
    UnsupportedHost,
    /// No backend can enact the request with the required guarantees.
    UnavailableBackend,
    /// An authored environment source cannot be used by the native backend.
    InvalidEnvironment,
    /// The executable exceeded the bounded preview read.
    ExecutableTooLarge,
}

impl Display for AcquisitionPreviewError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnresolvedExecutable => "executable is unavailable or unresolved",
            Self::UnresolvedPath => {
                "working directory is unavailable or outside its workspace path"
            }
            Self::UnavailableOutput => {
                "result destination is occupied or outside its workspace path"
            }
            Self::InvalidInvocation => "selector or typed arguments cannot be resolved",
            Self::UnsupportedHost => "bounded executable inspection is unavailable on this host",
            Self::UnavailableBackend => "backend cannot enforce the requested host capabilities",
            Self::InvalidEnvironment => "environment source is unavailable for the native backend",
            Self::ExecutableTooLarge => "executable exceeds the remaining preview byte limit",
        })
    }
}

impl Error for AcquisitionPreviewError {}

/// Resolves one invocation using an explicit shared executable-read budget.
/// The output path is selected without creating it. Workspace paths in the
/// output are relative to the prepared root and occupy one argv value each.
pub fn preview_invocation(
    input: &AcquisitionPreviewInput<'_>,
    remaining_bytes: &mut usize,
) -> Result<PlannedInvocationDto, AcquisitionPreviewError> {
    let root = input
        .workspace
        .canonicalize()
        .map_err(|_| AcquisitionPreviewError::UnresolvedPath)?;
    let target_root = input.target_root.as_str();
    let program = match input.runner.program() {
        RunnerProgram::Repository(path) => path,
        RunnerProgram::Locked { .. } => return Err(AcquisitionPreviewError::UnresolvedExecutable),
    };
    if crate::host_execution::reserved_worker_input(program) {
        return Err(AcquisitionPreviewError::UnresolvedExecutable);
    }
    let executable = program.as_str();
    if input.offline || !crate::host_execution::supports_native_local(input.runner) {
        return Err(AcquisitionPreviewError::UnavailableBackend);
    }
    if input.runner.environment().iter().any(|(name, binding)| {
        !crate::host_execution::native_environment_source_allowed(name, binding.source())
    }) || input
        .runner
        .secrets()
        .keys()
        .any(|name| name.as_str() == "PATH")
    {
        return Err(AcquisitionPreviewError::InvalidEnvironment);
    }
    let directory = format!(".eqm/work/{}/{}", input.binding, input.specification);
    let result_path = format!("{directory}/result.json");
    if !unused_output(&root, &result_path) {
        return Err(AcquisitionPreviewError::UnavailableOutput);
    }
    if crate::host_execution::reserved_worker_input(input.target_root)
        || !exact_path(&root, target_root).is_some_and(|path| path.is_dir())
    {
        return Err(AcquisitionPreviewError::UnresolvedPath);
    }
    let cwd = match input.runner.cwd() {
        WorkingDirectoryTemplate::TargetRoot => target_root,
        WorkingDirectoryTemplate::Repository(path) => {
            if crate::host_execution::reserved_worker_input(path)
                || !exact_path(&root, path.as_str()).is_some_and(|path| path.is_dir())
            {
                return Err(AcquisitionPreviewError::UnresolvedPath);
            }
            path.as_str()
        }
        WorkingDirectoryTemplate::ResultPath => &directory,
    };
    let selector = EvidenceSelectorDto::from(input.selector);
    let invalid = |_| AcquisitionPreviewError::InvalidInvocation;
    let selector_json =
        serde_json::to_string(&selector).map_err(|_| AcquisitionPreviewError::InvalidInvocation)?;
    let bindings = InvocationBindings::new(
        root.join(target_root),
        &selector_json,
        root.join(&result_path),
    )
    .map_err(invalid)?;
    substitute_argv(input.runner, &bindings).map_err(invalid)?;
    let executable_digest = digest_executable(&root, executable, remaining_bytes)?;
    let expected_cases = match input.selector {
        EvidenceSelector::Test { test_id, .. } => vec![test_id.as_str().to_owned()],
        _ => Vec::new(),
    };
    let argv = input
        .runner
        .args()
        .iter()
        .map(|argument| match argument {
            ArgumentTemplate::Literal(value) => {
                PlannedArgumentDto::Literal(value.as_str().to_owned())
            }
            ArgumentTemplate::TargetRoot => {
                PlannedArgumentDto::WorkspacePath(target_root.to_owned())
            }
            ArgumentTemplate::ResultPath => PlannedArgumentDto::WorkspacePath(result_path.clone()),
            ArgumentTemplate::SelectorJson => PlannedArgumentDto::Selector(selector.clone()),
        })
        .collect();
    let environment = input
        .runner
        .environment()
        .iter()
        .map(|(name, binding)| {
            let source = match binding.source() {
                EnvironmentSource::Literal(value) => {
                    PlannedEnvironmentDto::Literal(value.as_str().to_owned())
                }
                EnvironmentSource::TrustedPath => PlannedEnvironmentDto::TrustedPath,
                EnvironmentSource::CanonicalLocale => PlannedEnvironmentDto::CanonicalLocale,
                EnvironmentSource::UtcTimezone => PlannedEnvironmentDto::UtcTimezone,
            };
            (name.as_str().to_owned(), source)
        })
        .collect();
    let limits = input.runner.limits();
    Ok(PlannedInvocationDto {
        selection: format!("{}:{}", input.binding, input.specification),
        target: input.target.to_string(),
        runner: input.runner.id().to_string(),
        runner_revision: WireUint::new(input.runner.revision().get()),
        backend: input.runner.backend().to_string(),
        executable: executable.to_owned(),
        executable_digest: executable_digest.to_string(),
        cwd: cwd.to_owned(),
        argv,
        selector,
        expected_cases,
        environment,
        secret_references: input
            .runner
            .secrets()
            .iter()
            .map(|(name, secret)| {
                (
                    name.as_str().to_owned(),
                    secret.provider().as_str().to_owned(),
                )
            })
            .collect(),
        requested_guarantees: input
            .runner
            .guarantees()
            .iter()
            .map(ToString::to_string)
            .collect(),
        enforced_guarantees: Vec::new(),
        ambient_access_requires_approval: true,
        timeout_ms: WireUint::new(limits.timeout().get()),
        max_output_bytes: WireUint::new(limits.max_output_bytes().get()),
        max_concurrency: WireUint::new(limits.max_concurrency().get()),
        result_path,
    })
}

fn exact_path(root: &Path, relative: &str) -> Option<PathBuf> {
    let path = root.join(relative);
    (path.canonicalize().ok().as_ref() == Some(&path)).then_some(path)
}

fn unused_output(root: &Path, relative: &str) -> bool {
    let mut path = root.to_path_buf();
    let mut components = relative.split('/').peekable();
    while let Some(component) = components.next() {
        path.push(component);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return true,
            Ok(metadata) if metadata.is_dir() && components.peek().is_some() => {}
            _ => return false,
        }
    }
    false
}

pub(crate) fn digest_executable(
    root: &Path,
    relative: &str,
    remaining_bytes: &mut usize,
) -> Result<Sha256Digest, AcquisitionPreviewError> {
    use eqm_manifest::confined::{ConfinedFile, ConfinedReadError};

    let resolve_error = |error| match error {
        ConfinedReadError::TooLarge => AcquisitionPreviewError::ExecutableTooLarge,
        ConfinedReadError::UnsupportedHost => AcquisitionPreviewError::UnsupportedHost,
        _ => AcquisitionPreviewError::UnresolvedExecutable,
    };
    let file = ConfinedFile::open(root, Path::new(relative)).map_err(resolve_error)?;
    if !file.is_executable() {
        return Err(AcquisitionPreviewError::UnresolvedExecutable);
    }
    let bytes = file
        .read(eqm_domain::MAX_RAW_EVIDENCE_BYTES, remaining_bytes)
        .map_err(resolve_error)?;
    Ok(Sha256Digest::hash_content(&bytes))
}
