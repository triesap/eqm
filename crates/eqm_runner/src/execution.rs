//! Bounded shell-free local process execution.

use crate::process::{ProcessError, ProcessOutcome, supervise};
use crate::{
    InvocationBindings, OutputRedaction, ResolvedProgram, ResolvedRunner, substitute_argv,
};
use eqm_domain::{
    EnvironmentName, EnvironmentSource, RunnerBackend, Sha256Digest, WorkingDirectoryTemplate,
};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Cloneable cooperative cancellation signal.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    /// Requests cancellation of the associated process execution.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Reports whether cancellation was requested for this execution.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Trusted invocation data unavailable to authored manifests.
pub struct LocalExecutionContext {
    /// Canonicalizable workspace root.
    pub workspace_root: PathBuf,
    /// Trusted fixed PATH used only by explicit `trusted_path` bindings.
    pub trusted_path: Box<str>,
    /// Values resolved by a trusted secret provider and never rendered.
    pub secrets: BTreeMap<EnvironmentName, Box<str>>,
    /// Cooperative cancellation token.
    pub cancellation: CancellationToken,
}

/// Terminal process classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionOutcome {
    /// Exit status was zero.
    Succeeded,
    /// Exit status was nonzero or unavailable.
    Failed(Option<i32>),
    /// Definition timeout elapsed.
    TimedOut,
    /// Cancellation was requested.
    Cancelled,
    /// Stdout or stderr exceeded its independent cap.
    OutputLimitExceeded,
}

/// Bounded retained process output and terminal state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionReport {
    /// Terminal classification.
    pub outcome: ExecutionOutcome,
    /// Bounded stdout prefix. Secret-bearing invocations retain no stream bytes.
    pub stdout: Vec<u8>,
    /// Bounded stderr prefix. Secret-bearing invocations retain no stream bytes.
    pub stderr: Vec<u8>,
    /// Whether either raw stream or its UTF-8 rendering exceeded the cap.
    pub output_truncated: bool,
}

/// Executes one resolved `local` runner without a shell.
pub fn execute_local_process(
    runner: &ResolvedRunner,
    bindings: &InvocationBindings,
    context: &LocalExecutionContext,
) -> Result<ExecutionReport, LocalExecutionError> {
    execute_local(runner, bindings, context, None)
}

/// Independently selected bytes for one immutable local program.
pub struct LockedLocalProgram {
    /// Exact identity selected by the operator.
    pub identity: eqm_domain::RepositoryIdentity,
    /// Exact digest selected by the operator.
    pub digest: Sha256Digest,
    /// Canonical executable path on a read-only mount.
    pub path: PathBuf,
}

/// Executes a local runner using an independently approved immutable executable.
pub fn execute_locked_local_process(
    runner: &ResolvedRunner,
    bindings: &InvocationBindings,
    context: &LocalExecutionContext,
    program: &LockedLocalProgram,
) -> Result<ExecutionReport, LocalExecutionError> {
    if !matches!(runner.program(), ResolvedProgram::Locked { .. }) {
        return Err(LocalExecutionError::ProgramUnavailable);
    }
    execute_local(runner, bindings, context, Some(program))
}

fn execute_local(
    runner: &ResolvedRunner,
    bindings: &InvocationBindings,
    context: &LocalExecutionContext,
    locked: Option<&LockedLocalProgram>,
) -> Result<ExecutionReport, LocalExecutionError> {
    if runner.definition().backend() != RunnerBackend::Local {
        return Err(LocalExecutionError::WrongBackend);
    }
    let workspace = fs::canonicalize(&context.workspace_root)
        .map_err(|_| LocalExecutionError::InvalidWorkspace)?;
    let target_root = confined_existing(bindings.target_root(), &workspace)?;
    let result_parent = bindings
        .result_path()
        .parent()
        .ok_or(LocalExecutionError::PathEscape)?;
    let result_parent = confined_existing(result_parent, &workspace)?;
    let program = match runner.program() {
        ResolvedProgram::Repository { path, digest } => {
            let program = workspace.join(path.as_str());
            confined_existing(&program, &workspace)?;
            let bytes = eqm_manifest::confined::read_confined(
                &workspace,
                Path::new(path.as_str()),
                eqm_domain::MAX_RAW_EVIDENCE_BYTES,
            )
            .map_err(|_| LocalExecutionError::ProgramUnavailable)?;
            if Sha256Digest::hash_content(&bytes) != *digest {
                return Err(LocalExecutionError::ProgramDigestMismatch);
            }
            program
        }
        ResolvedProgram::Locked { resolved, digest } => {
            let approved = locked
                .filter(|value| &value.identity == resolved && &value.digest == digest)
                .ok_or(LocalExecutionError::ProgramUnavailable)?;
            immutable_program(approved)?
        }
    };
    let cwd = match runner.definition().cwd() {
        WorkingDirectoryTemplate::TargetRoot => target_root,
        WorkingDirectoryTemplate::Repository(path) => {
            confined_existing(&workspace.join(path.as_str()), &workspace)?
        }
        WorkingDirectoryTemplate::ResultPath => result_parent,
    };
    let argv = substitute_argv(runner.definition(), bindings)
        .map_err(|_| LocalExecutionError::InvalidArguments)?;
    let mut command = Command::new(program);
    command
        .args(argv)
        .current_dir(cwd)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for binding in runner.definition().environment().values() {
        let value = match binding.source() {
            EnvironmentSource::Literal(value) => value.as_str(),
            EnvironmentSource::TrustedPath => context.trusted_path.as_ref(),
            EnvironmentSource::CanonicalLocale => "C.UTF-8",
            EnvironmentSource::UtcTimezone => "UTC",
        };
        command.env(binding.name().as_str(), value);
    }
    if runner.definition().secrets().len() != context.secrets.len() {
        return Err(LocalExecutionError::SecretMismatch);
    }
    for binding in runner.definition().secrets().values() {
        let value = context
            .secrets
            .get(binding.name())
            .ok_or(LocalExecutionError::SecretMismatch)?;
        command.env(binding.name().as_str(), value.as_ref());
    }
    let cap = usize::try_from(runner.definition().limits().max_output_bytes().get())
        .map_err(|_| LocalExecutionError::OutputLimitInvalid)?;
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(
            runner.definition().limits().timeout().get(),
        ))
        .ok_or(LocalExecutionError::TimeoutInvalid)?;
    let process =
        supervise(command, None, (cap, cap), deadline, &context.cancellation).map_err(|error| {
            match error {
                ProcessError::Spawn => LocalExecutionError::SpawnFailed,
                ProcessError::Input | ProcessError::Pipes => LocalExecutionError::PipeUnavailable,
                ProcessError::Output => LocalExecutionError::OutputReadFailed,
                ProcessError::Observe => LocalExecutionError::ProcessObservationFailed,
                ProcessError::Signal => LocalExecutionError::ProcessSignalFailed,
                ProcessError::Reap => LocalExecutionError::ReapFailed,
                ProcessError::CleanupTimeout => LocalExecutionError::CleanupTimeout,
            }
        })?;
    let outcome = match process.outcome {
        ProcessOutcome::Exited(status) if status.success() => ExecutionOutcome::Succeeded,
        ProcessOutcome::Exited(status) => ExecutionOutcome::Failed(status.code()),
        ProcessOutcome::Cancelled => ExecutionOutcome::Cancelled,
        ProcessOutcome::TimedOut => ExecutionOutcome::TimedOut,
        ProcessOutcome::Overflow => ExecutionOutcome::OutputLimitExceeded,
    };
    let redaction = OutputRedaction::new(&context.secrets);
    let (stdout, stdout_truncated) = redaction.retained_stream(&process.stdout, cap);
    let (stderr, stderr_truncated) = redaction.retained_stream(&process.stderr, cap);
    Ok(ExecutionReport {
        outcome,
        stdout,
        stderr,
        output_truncated: stdout_truncated
            || stderr_truncated
            || outcome == ExecutionOutcome::OutputLimitExceeded,
    })
}

fn immutable_program(approved: &LockedLocalProgram) -> Result<PathBuf, LocalExecutionError> {
    use eqm_manifest::confined::{ConfinedFile, directory_mount_is_read_only};

    let unavailable = LocalExecutionError::ProgramUnavailable;
    let parent = approved.path.parent().ok_or(unavailable)?;
    let name = approved.path.file_name().ok_or(unavailable)?;
    if !approved.path.is_absolute()
        || approved.path.canonicalize().ok().as_ref() != Some(&approved.path)
        || !directory_mount_is_read_only(parent).map_err(|_| unavailable)?
    {
        return Err(unavailable);
    }
    let file = ConfinedFile::open(parent, Path::new(name)).map_err(|_| unavailable)?;
    if !file.is_executable() || !file.mount_is_read_only().map_err(|_| unavailable)? {
        return Err(unavailable);
    }
    let mut remaining = eqm_domain::MAX_RAW_EVIDENCE_BYTES;
    let bytes = file
        .read(eqm_domain::MAX_RAW_EVIDENCE_BYTES, &mut remaining)
        .map_err(|_| unavailable)?;
    if Sha256Digest::hash_content(&bytes) != approved.digest {
        return Err(LocalExecutionError::ProgramDigestMismatch);
    }
    Ok(approved.path.clone())
}

fn confined_existing(path: &Path, root: &Path) -> Result<PathBuf, LocalExecutionError> {
    let path = fs::canonicalize(path).map_err(|_| LocalExecutionError::PathUnavailable)?;
    if path == root || path.starts_with(root) {
        Ok(path)
    } else {
        Err(LocalExecutionError::PathEscape)
    }
}

/// Local execution setup or supervision failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalExecutionError {
    /// Runner uses a different backend.
    WrongBackend,
    /// Workspace cannot be canonicalized.
    InvalidWorkspace,
    /// A required confined path does not exist.
    PathUnavailable,
    /// A path resolves outside the workspace.
    PathEscape,
    /// Executable cannot be used by this backend.
    ProgramUnavailable,
    /// Repository executable content differs from its resolved digest.
    ProgramDigestMismatch,
    /// Invocation arguments are invalid.
    InvalidArguments,
    /// Secret values do not exactly match declared bindings.
    SecretMismatch,
    /// Process could not be created.
    SpawnFailed,
    /// Child pipes were unavailable.
    PipeUnavailable,
    /// Output cap cannot be represented safely.
    OutputLimitInvalid,
    /// Timeout cannot be represented safely.
    TimeoutInvalid,
    /// A bounded output reader failed.
    OutputReadFailed,
    /// The owned process or its pipes could not be observed.
    ProcessObservationFailed,
    /// The owned worker group could not be stopped.
    ProcessSignalFailed,
    /// The worker could not be reaped.
    ReapFailed,
    /// Cleanup exceeded the synchronous budget.
    CleanupTimeout,
}

impl Display for LocalExecutionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for LocalExecutionError {}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{RunnerResolutionAuthority, resolve_runner};
    use eqm_domain::{
        ArgumentTemplate, DurationMillis, Extensions, PositiveCount, RepoPath, Revision,
        RunnerDefinition, RunnerId, RunnerLimits, RunnerProgram, SelectorText,
    };
    use std::collections::BTreeSet;
    use std::error::Error;
    use std::thread;

    fn fixture(
        source: &str,
        args: Vec<ArgumentTemplate>,
        timeout: u64,
        cap: u64,
    ) -> Result<(tempfile::TempDir, ResolvedRunner, InvocationBindings), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        fs::create_dir_all(root.path().join("target"))?;
        fs::create_dir_all(root.path().join("results"))?;
        let program_path = source.strip_prefix('/').ok_or("absolute source required")?;
        let program_repo_path = RepoPath::new(program_path)?;
        let digest = Sha256Digest::hash_content(&fs::read(source)?);
        let definition = RunnerDefinition::new(
            RunnerId::new("runner.tests")?,
            Revision::new(1)?,
            vec!["owner://team/platform".parse()?],
            RunnerBackend::Local,
            RunnerProgram::Repository(program_repo_path.clone()),
            args,
            None,
            Vec::new(),
            Vec::new(),
            RunnerLimits::new(
                DurationMillis::new(timeout)?,
                PositiveCount::new(cap)?,
                None,
            )?,
            Vec::new(),
            Extensions::default(),
        )?;
        let authority = RunnerResolutionAuthority {
            id: RunnerId::new("runner.tests")?,
            revision: Revision::new(1)?,
            backends: BTreeSet::from([RunnerBackend::Local]),
            repository_programs: BTreeMap::from([(program_repo_path, digest)]),
            backend_guarantees: BTreeMap::from([(RunnerBackend::Local, BTreeSet::new())]),
            maximum_timeout: DurationMillis::new(timeout)?,
            maximum_output_bytes: PositiveCount::new(cap)?,
            maximum_concurrency: PositiveCount::ONE,
        };
        let runner = resolve_runner(&definition, &authority)?;
        let bindings = InvocationBindings::new(
            root.path().join("target"),
            "{}",
            root.path().join("results/result.json"),
        )?;
        Ok((root, runner, bindings))
    }

    fn context(_root: &Path) -> LocalExecutionContext {
        LocalExecutionContext {
            workspace_root: PathBuf::from("/"),
            trusted_path: "/usr/bin:/bin".into(),
            secrets: BTreeMap::new(),
            cancellation: CancellationToken::default(),
        }
    }

    #[test]
    fn success_failure_timeout_and_cap_are_classified() -> Result<(), Box<dyn Error>> {
        let (root, runner, bindings) = fixture(
            "/bin/echo",
            vec![ArgumentTemplate::Literal(SelectorText::new("hello")?)],
            1_000,
            128,
        )?;
        let success = execute_local_process(&runner, &bindings, &context(root.path()))?;
        assert_eq!(success.outcome, ExecutionOutcome::Succeeded);
        assert_eq!(success.stdout, b"hello\n");

        let (root, runner, bindings) = fixture("/usr/bin/false", Vec::new(), 1_000, 128)?;
        assert_eq!(
            execute_local_process(&runner, &bindings, &context(root.path()))?.outcome,
            ExecutionOutcome::Failed(Some(1))
        );

        let (root, runner, bindings) = fixture(
            "/bin/sleep",
            vec![ArgumentTemplate::Literal(SelectorText::new("1")?)],
            20,
            128,
        )?;
        assert_eq!(
            execute_local_process(&runner, &bindings, &context(root.path()))?.outcome,
            ExecutionOutcome::TimedOut
        );

        let (root, runner, bindings) = fixture("/usr/bin/yes", Vec::new(), 1_000, 32)?;
        let capped = execute_local_process(&runner, &bindings, &context(root.path()))?;
        assert_eq!(capped.outcome, ExecutionOutcome::OutputLimitExceeded);
        assert_eq!(capped.stdout.len(), 32);
        Ok(())
    }

    #[test]
    fn cancellation_is_terminal() -> Result<(), Box<dyn Error>> {
        let (root, runner, bindings) = fixture(
            "/bin/sleep",
            vec![ArgumentTemplate::Literal(SelectorText::new("1")?)],
            2_000,
            128,
        )?;
        let execution_context = context(root.path());
        let token = execution_context.cancellation.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            token.cancel();
        });
        assert_eq!(
            execute_local_process(&runner, &bindings, &execution_context)?.outcome,
            ExecutionOutcome::Cancelled
        );
        Ok(())
    }
}
