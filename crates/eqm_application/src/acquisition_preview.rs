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
    let executable = match input.runner.program() {
        RunnerProgram::Repository(path) => path.as_str(),
        RunnerProgram::Locked { .. } => return Err(AcquisitionPreviewError::UnresolvedExecutable),
    };
    if input.offline || !crate::host_execution::supports_native_local(input.runner) {
        return Err(AcquisitionPreviewError::UnavailableBackend);
    }
    if input.runner.environment().iter().any(|(name, binding)| {
        !crate::host_execution::native_environment_source_allowed(name, binding.source())
    }) {
        return Err(AcquisitionPreviewError::InvalidEnvironment);
    }
    let directory = format!(".eqm/work/{}/{}", input.binding, input.specification);
    let result_path = format!("{directory}/result.json");
    if !unused_output(&root, &result_path) {
        return Err(AcquisitionPreviewError::UnavailableOutput);
    }
    if !exact_path(&root, target_root).is_some_and(|path| path.is_dir()) {
        return Err(AcquisitionPreviewError::UnresolvedPath);
    }
    let cwd = match input.runner.cwd() {
        WorkingDirectoryTemplate::TargetRoot => target_root,
        WorkingDirectoryTemplate::Repository(path) => {
            if !exact_path(&root, path.as_str()).is_some_and(|path| path.is_dir()) {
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
    let path =
        exact_path(&root, executable).ok_or(AcquisitionPreviewError::UnresolvedExecutable)?;
    let executable_digest = digest_executable(&root, executable, &path, remaining_bytes)?;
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

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn digest_executable(
    root: &Path,
    relative: &str,
    path: &Path,
    remaining_bytes: &mut usize,
) -> Result<Sha256Digest, AcquisitionPreviewError> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, open, openat, statat};
    use std::fs::File;
    use std::os::unix::fs::MetadataExt;

    let invalid = |_| AcquisitionPreviewError::UnresolvedExecutable;
    let directory_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut directory = open(root, directory_flags, Mode::empty()).map_err(invalid)?;
    let mut components = relative.split('/').peekable();
    let name = loop {
        let component = components
            .next()
            .ok_or(AcquisitionPreviewError::UnresolvedExecutable)?;
        if components.peek().is_none() {
            break component;
        }
        directory =
            openat(&directory, component, directory_flags, Mode::empty()).map_err(invalid)?;
    };
    let entry = statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(invalid)?;
    if FileType::from_raw_mode(entry.st_mode) != FileType::RegularFile {
        return Err(AcquisitionPreviewError::UnresolvedExecutable);
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(openat(&directory, name, flags, Mode::empty()).map_err(invalid)?);
    let opened = fstat(&file).map_err(invalid)?;
    let before = file
        .metadata()
        .map_err(|_| AcquisitionPreviewError::UnresolvedExecutable)?;
    if !before.is_file()
        || before.mode() & 0o111 == 0
        || opened.st_dev != entry.st_dev
        || opened.st_ino != entry.st_ino
    {
        return Err(AcquisitionPreviewError::UnresolvedExecutable);
    }
    let bytes = read_executable_snapshot(&file, before.len(), remaining_bytes)?;
    let after = file
        .metadata()
        .map_err(|_| AcquisitionPreviewError::UnresolvedExecutable)?;
    let named_entry =
        fs::symlink_metadata(path).map_err(|_| AcquisitionPreviewError::UnresolvedExecutable)?;
    if !named_entry.is_file()
        || named_entry.dev() != after.dev()
        || named_entry.ino() != after.ino()
        || named_entry.ctime() != after.ctime()
        || named_entry.ctime_nsec() != after.ctime_nsec()
        || before.mode() != after.mode()
        || before.len() != after.len()
        || after.len() != bytes.len() as u64
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
        || path.canonicalize().ok().as_deref() != Some(path)
    {
        return Err(AcquisitionPreviewError::UnresolvedExecutable);
    }
    Ok(Sha256Digest::hash_content(&bytes))
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn read_executable_snapshot(
    file: &fs::File,
    expected_bytes: u64,
    remaining_bytes: &mut usize,
) -> Result<Vec<u8>, AcquisitionPreviewError> {
    use std::io::Read;

    let limit = (*remaining_bytes).min(eqm_domain::MAX_RAW_EVIDENCE_BYTES);
    if expected_bytes > limit as u64 {
        return Err(AcquisitionPreviewError::ExecutableTooLarge);
    }
    let mut bytes = Vec::new();
    let read = file.take(expected_bytes).read_to_end(&mut bytes);
    *remaining_bytes -= bytes.len();
    read.map_err(|_| AcquisitionPreviewError::UnresolvedExecutable)?;
    if bytes.len() as u64 != expected_bytes
        || file
            .metadata()
            .map_err(|_| AcquisitionPreviewError::UnresolvedExecutable)?
            .len()
            != expected_bytes
    {
        return Err(AcquisitionPreviewError::UnresolvedExecutable);
    }
    Ok(bytes)
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
)))]
fn digest_executable(
    _: &Path,
    _: &str,
    _: &Path,
    _: &mut usize,
) -> Result<Sha256Digest, AcquisitionPreviewError> {
    Err(AcquisitionPreviewError::UnsupportedHost)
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
    use std::io::{Seek, Write};

    #[test]
    fn growth_at_the_ceiling_spends_only_the_remaining_budget() -> Result<(), Box<dyn Error>> {
        let mut file = tempfile::tempfile()?;
        file.write_all(b"byte")?;
        let expected = file.metadata()?.len();
        let mut remaining = 4;
        file.write_all(b"s")?;
        file.rewind()?;
        assert_eq!(
            read_executable_snapshot(&file, expected, &mut remaining),
            Err(AcquisitionPreviewError::UnresolvedExecutable)
        );
        assert_eq!(remaining, 0);
        assert_eq!(file.stream_position()?, expected);
        Ok(())
    }
}
