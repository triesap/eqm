//! Native checks for independently admitted acquisition backends.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use eqm_application::acquisition::{
    AcquisitionBackend, AcquisitionError, AcquisitionScheduler, BackendExecutionError,
    ContainerExecutor, ScheduledJob, ScheduledOutcome, dispatch_acquisition,
};
use eqm_domain::{
    DurationMillis, Extensions, PositiveCount, RepositoryIdentity, Revision, RunnerBackend,
    RunnerDefinition, RunnerGuarantee, RunnerId, RunnerLimits, RunnerProgram, Sha256Digest,
};
use eqm_runner::{
    CancellationToken, ContainerAuthority, ContainerError, ContainerPlan, ExecutionOutcome,
    ExecutionReport, InvocationBindings, LocalExecutionContext, LocalExecutionError,
    LockedLocalProgram, ResolvedRunner, RunnerResolutionAuthority, WorkerRootAuthority,
    capture_worker_source_digest, resolve_runner,
};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

fn locked_runner(
    backend: RunnerBackend,
    identity: &RepositoryIdentity,
    digest: Sha256Digest,
    guarantees: &BTreeSet<RunnerGuarantee>,
) -> Result<ResolvedRunner, Box<dyn Error>> {
    let id = RunnerId::new("runner.dispatch")?;
    let revision = Revision::new(1)?;
    let timeout = DurationMillis::new(3000)?;
    let output = PositiveCount::new(1024)?;
    let definition = RunnerDefinition::new(
        id.clone(),
        revision,
        vec!["owner://team/platform".parse()?],
        backend,
        RunnerProgram::Locked {
            resolved: identity.clone(),
            digest,
        },
        vec![],
        None,
        vec![],
        vec![],
        RunnerLimits::new(timeout, output, None)?,
        vec![],
        Extensions::default(),
    )?;
    Ok(resolve_runner(
        &definition,
        &RunnerResolutionAuthority {
            id,
            revision,
            backends: BTreeSet::from([backend]),
            repository_programs: BTreeMap::new(),
            backend_guarantees: BTreeMap::from([(backend, guarantees.clone())]),
            maximum_timeout: timeout,
            maximum_output_bytes: output,
            maximum_concurrency: PositiveCount::ONE,
        },
    )?)
}

#[test]
fn scheduled_native_work_uses_the_authorized_dispatcher() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let path = PathBuf::from("/usr/bin/true");
    let digest = Sha256Digest::hash_content(&fs::read(&path)?);
    let identity = "https://fixtures.example/test/program".parse()?;
    let runner = locked_runner(RunnerBackend::Local, &identity, digest, &BTreeSet::new())?;
    let approved = LockedLocalProgram {
        identity,
        digest,
        path,
    };
    let bindings = InvocationBindings::new(root.clone(), "{}", root.join("result.json"))?;
    let resource = Sha256Digest::hash_content(b"disposable native execution resource");
    let one = NonZeroUsize::MIN;
    let cancellation = CancellationToken::default();
    let scheduler = AcquisitionScheduler::new(one, one, BTreeSet::from([resource]));
    let job = ScheduledJob {
        resources: BTreeSet::from([resource]),
        input: (&runner, &bindings),
    };
    let results = scheduler.run(&[job], one, &cancellation, |(runner, bindings), token| {
        let context = LocalExecutionContext {
            workspace_root: root.clone(),
            trusted_path: "".into(),
            secrets: BTreeMap::new(),
            cancellation: token.clone(),
        };
        dispatch_acquisition(
            runner,
            bindings,
            AcquisitionBackend::Local {
                context: &context,
                locked_program: Some(&approved),
            },
        )
    })?;
    assert!(
        matches!(results.as_slice(), [ScheduledOutcome::Finished(Ok(report))] if report.outcome == ExecutionOutcome::Succeeded)
    );
    Ok(())
}

#[test]
fn locked_native_dispatch_requires_the_independent_immutable_program() -> Result<(), Box<dyn Error>>
{
    let workspace = tempfile::tempdir()?;
    let root = workspace.path().canonicalize()?;
    let bindings = InvocationBindings::new(root.clone(), "{}", root.join("result.json"))?;
    let context = LocalExecutionContext {
        workspace_root: root.clone(),
        trusted_path: "".into(),
        secrets: BTreeMap::new(),
        cancellation: CancellationToken::default(),
    };
    let path = PathBuf::from("/usr/bin/true");
    let digest = Sha256Digest::hash_content(&fs::read(&path)?);
    let identity = "https://fixtures.example/test/program".parse()?;
    let runner = locked_runner(RunnerBackend::Local, &identity, digest, &BTreeSet::new())?;
    let execute = |locked_program: Option<&LockedLocalProgram>| {
        dispatch_acquisition(
            &runner,
            &bindings,
            AcquisitionBackend::Local {
                context: &context,
                locked_program,
            },
        )
    };
    assert!(matches!(
        execute(None),
        Err(BackendExecutionError::Unavailable)
    ));
    let mut approved = LockedLocalProgram {
        identity,
        digest,
        path,
    };
    assert_eq!(
        execute(Some(&approved))?.outcome,
        ExecutionOutcome::Succeeded
    );
    approved.path = PathBuf::from("/usr/bin/false");
    assert!(matches!(
        execute(Some(&approved)),
        Err(BackendExecutionError::Local(
            LocalExecutionError::ProgramDigestMismatch
        ))
    ));
    fs::copy("/usr/bin/true", root.join("copy"))?;
    approved.path = root.join("copy");
    assert!(matches!(
        execute(Some(&approved)),
        Err(BackendExecutionError::Local(
            LocalExecutionError::ProgramUnavailable
        ))
    ));
    Ok(())
}

struct RecordingRuntime {
    digest: Sha256Digest,
    executed: Cell<bool>,
}

impl ContainerExecutor for RecordingRuntime {
    fn configuration_digest(&self) -> Sha256Digest {
        self.digest
    }

    fn execute(
        &self,
        plan: &ContainerPlan,
        limits: RunnerLimits,
        _: &CancellationToken,
    ) -> Result<ExecutionReport, AcquisitionError> {
        assert_eq!(plan.runtime_configuration_digest(), self.digest);
        assert_eq!(limits.max_output_bytes().get(), 1024);
        assert!(plan.guarantees().contains(&RunnerGuarantee::NetworkDenied));
        assert_ne!(plan.worker_roots().source(), plan.worker_roots().output());
        self.executed.set(true);
        Ok(ExecutionReport {
            outcome: ExecutionOutcome::Succeeded,
            stdout: vec![],
            stderr: vec![],
            output_truncated: false,
        })
    }
}

#[test]
fn container_dispatch_checks_runtime_image_and_guarantees_before_executor()
-> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let root = workspace.path().canonicalize()?;
    let output = root.join("output");
    let protected = root.join("protected");
    fs::create_dir(&output)?;
    fs::create_dir(&protected)?;
    let source = Path::new("/System/Library/CoreServices/Finder.app/Contents/Resources/en.lproj")
        .canonicalize()?;
    let bindings = InvocationBindings::new(source.clone(), "{}", output.join("result.json"))?;
    let identity = "https://fixtures.example/test/image".parse()?;
    let digest = Sha256Digest::hash_content(b"image");
    let guarantees = BTreeSet::from([
        RunnerGuarantee::ReadOnlySource,
        RunnerGuarantee::IsolatedProcess,
        RunnerGuarantee::NetworkDenied,
    ]);
    let runner = locked_runner(RunnerBackend::Container, &identity, digest, &guarantees)?;
    let runtime = RecordingRuntime {
        digest: Sha256Digest::hash_content(b"runtime"),
        executed: Cell::new(false),
    };
    let mut authority = ContainerAuthority {
        available: false,
        images: BTreeMap::from([(identity, digest)]),
        enforceable_guarantees: guarantees,
        runtime_configuration_digest: runtime.digest,
        worker_roots: Some(WorkerRootAuthority {
            source_digest: capture_worker_source_digest(&source)?,
            source_root: source,
            output_root: output,
            protected_roots: BTreeSet::from([protected]),
        }),
    };
    let cancellation = CancellationToken::default();
    let execute = |authority: &ContainerAuthority| {
        dispatch_acquisition(
            &runner,
            &bindings,
            AcquisitionBackend::Container {
                authority,
                executor: &runtime,
                cancellation: &cancellation,
            },
        )
    };
    assert!(matches!(
        execute(&authority),
        Err(BackendExecutionError::ContainerPlan(
            ContainerError::Unavailable
        ))
    ));
    authority.available = true;
    authority.runtime_configuration_digest = Sha256Digest::hash_content(b"other runtime");
    assert!(matches!(
        execute(&authority),
        Err(BackendExecutionError::Unavailable)
    ));
    authority.runtime_configuration_digest = runtime.digest;
    let allowed_images = std::mem::take(&mut authority.images);
    assert!(matches!(
        execute(&authority),
        Err(BackendExecutionError::ContainerPlan(
            ContainerError::ImageNotAuthorized
        ))
    ));
    authority.images = allowed_images;
    authority
        .enforceable_guarantees
        .remove(&RunnerGuarantee::NetworkDenied);
    assert!(matches!(
        execute(&authority),
        Err(BackendExecutionError::ContainerPlan(
            ContainerError::GuaranteeNotEnforceable
        ))
    ));
    assert!(!runtime.executed.get());
    authority
        .enforceable_guarantees
        .insert(RunnerGuarantee::NetworkDenied);
    assert_eq!(execute(&authority)?.outcome, ExecutionOutcome::Succeeded);
    assert!(runtime.executed.get());
    Ok(())
}
