//! Digest-pinned container execution planning with explicit availability.

use crate::worker_roots::verify_worker_roots;
use crate::{
    InvocationBindings, ResolvedProgram, ResolvedRunner, VerifiedWorkerRoots, WorkerRootAuthority,
    WorkerRootError, substitute_argv,
};
use eqm_domain::{
    RepositoryIdentity, RunnerBackend, RunnerGuarantee, Sha256Digest, WorkingDirectoryTemplate,
};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::path::{Path, PathBuf};

/// Independently configured container runtime authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContainerAuthority {
    /// Whether a tested runtime integration is configured on this host.
    pub available: bool,
    /// Exact immutable image identities and allowed content digests.
    pub images: BTreeMap<RepositoryIdentity, Sha256Digest>,
    /// Guarantees the configured runtime demonstrably enforces.
    pub enforceable_guarantees: BTreeSet<RunnerGuarantee>,
    /// Exact runtime configuration digest.
    pub runtime_configuration_digest: Sha256Digest,
    /// Independently approved source, output, and protected roots for this worker.
    pub worker_roots: Option<WorkerRootAuthority>,
}

/// Complete shell-free container invocation plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContainerPlan {
    image: RepositoryIdentity,
    image_digest: Sha256Digest,
    runtime_configuration_digest: Sha256Digest,
    argv: Vec<String>,
    guarantees: BTreeSet<RunnerGuarantee>,
    worker_roots: VerifiedWorkerRoots,
    cwd: PathBuf,
}

impl ContainerPlan {
    /// Returns the approved immutable image source identity.
    #[must_use]
    pub const fn image(&self) -> &RepositoryIdentity {
        &self.image
    }

    /// Returns the exact approved image content digest.
    #[must_use]
    pub const fn image_digest(&self) -> Sha256Digest {
        self.image_digest
    }

    /// Returns the exact tested runtime configuration.
    #[must_use]
    pub const fn runtime_configuration_digest(&self) -> Sha256Digest {
        self.runtime_configuration_digest
    }

    /// Returns substituted one-value-per-element argv.
    #[must_use]
    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    /// Returns the guarantee set required of the configured backend.
    #[must_use]
    pub const fn guarantees(&self) -> &BTreeSet<RunnerGuarantee> {
        &self.guarantees
    }

    /// Returns the verified host-side read-only source and writable staging roots.
    #[must_use]
    pub const fn worker_roots(&self) -> &VerifiedWorkerRoots {
        &self.worker_roots
    }

    /// Returns the exact working directory within the approved roots.
    #[must_use]
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }
}

/// Validates one container runner without silently selecting a local backend.
pub fn prepare_container_execution(
    runner: &ResolvedRunner,
    bindings: &InvocationBindings,
    authority: &ContainerAuthority,
) -> Result<ContainerPlan, ContainerError> {
    prepare_container_plan(runner, bindings, authority, verify_worker_roots)
}

fn prepare_container_plan(
    runner: &ResolvedRunner,
    bindings: &InvocationBindings,
    authority: &ContainerAuthority,
    verify_roots: impl FnOnce(
        &WorkerRootAuthority,
        &Path,
        &Path,
    ) -> Result<VerifiedWorkerRoots, WorkerRootError>,
) -> Result<ContainerPlan, ContainerError> {
    if runner.definition().backend() != RunnerBackend::Container {
        return Err(ContainerError::WrongBackend);
    }
    if !authority.available {
        return Err(ContainerError::Unavailable);
    }
    let ResolvedProgram::Locked { resolved, digest } = runner.program() else {
        return Err(ContainerError::ImageNotLocked);
    };
    if authority.images.get(resolved) != Some(digest) {
        return Err(ContainerError::ImageNotAuthorized);
    }
    let mut guarantees = runner.definition().guarantees().clone();
    guarantees.extend(runner.approved_guarantees().iter().copied());
    guarantees.extend([
        RunnerGuarantee::ReadOnlySource,
        RunnerGuarantee::IsolatedProcess,
    ]);
    if !guarantees.is_subset(&authority.enforceable_guarantees) {
        return Err(ContainerError::GuaranteeNotEnforceable);
    }
    let roots = authority
        .worker_roots
        .as_ref()
        .ok_or(ContainerError::WorkerRootsUnavailable)?;
    let worker_roots = verify_roots(roots, bindings.target_root(), bindings.result_path())
        .map_err(ContainerError::WorkerRoots)?;
    let cwd = match runner.definition().cwd() {
        WorkingDirectoryTemplate::TargetRoot => bindings.target_root().to_path_buf(),
        WorkingDirectoryTemplate::Repository(path) => worker_roots.source().join(path.as_str()),
        WorkingDirectoryTemplate::ResultPath => worker_roots.output().to_path_buf(),
    };
    if !cwd.is_dir() || cwd.canonicalize().ok().as_ref() != Some(&cwd) {
        return Err(ContainerError::WorkerRoots(WorkerRootError::Path));
    }
    let argv = substitute_argv(runner.definition(), bindings)
        .map_err(|_| ContainerError::InvalidArguments)?;
    Ok(ContainerPlan {
        image: resolved.clone(),
        image_digest: *digest,
        runtime_configuration_digest: authority.runtime_configuration_digest,
        argv,
        guarantees,
        worker_roots,
        cwd,
    })
}

/// Container validation or availability failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContainerError {
    /// Runner uses a different backend.
    WrongBackend,
    /// No tested container runtime is configured.
    Unavailable,
    /// Container program was not an immutable locked image.
    ImageNotLocked,
    /// Image identity or digest differs from runtime authority.
    ImageNotAuthorized,
    /// A requested guarantee lacks an enforcement proof.
    GuaranteeNotEnforceable,
    /// The operator supplied no approved immutable source or staging roots.
    WorkerRootsUnavailable,
    /// A supplied worker root failed actual verification.
    WorkerRoots(WorkerRootError),
    /// Typed argv preparation failed.
    InvalidArguments,
}

impl Display for ContainerError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for ContainerError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RunnerResolutionAuthority, resolve_runner};
    use eqm_domain::{
        ArgumentTemplate, DurationMillis, Extensions, PositiveCount, Revision, RunnerDefinition,
        RunnerId, RunnerLimits, RunnerProgram,
    };
    use std::error::Error;
    use std::fs;

    struct Fixture {
        _directory: tempfile::TempDir,
        runner: ResolvedRunner,
        bindings: InvocationBindings,
        authority: ContainerAuthority,
    }

    fn fixture() -> Result<Fixture, Box<dyn Error>> {
        let image: RepositoryIdentity = "https://registry.example/images/test".parse()?;
        let digest = Sha256Digest::hash_content(b"image");
        let guarantees = BTreeSet::from([
            RunnerGuarantee::NetworkDenied,
            RunnerGuarantee::ReadOnlySource,
            RunnerGuarantee::IsolatedProcess,
            RunnerGuarantee::ResourceLimited,
        ]);
        let definition = RunnerDefinition::new(
            RunnerId::new("runner.container")?,
            Revision::new(1)?,
            vec!["owner://team/platform".parse()?],
            RunnerBackend::Container,
            RunnerProgram::Locked {
                resolved: image.clone(),
                digest,
            },
            vec![ArgumentTemplate::SelectorJson],
            None,
            Vec::new(),
            Vec::new(),
            RunnerLimits::new(
                DurationMillis::new(30_000)?,
                PositiveCount::new(1_024)?,
                None,
            )?,
            guarantees.iter().copied().collect(),
            Extensions::default(),
        )?;
        let runner = resolve_runner(
            &definition,
            &RunnerResolutionAuthority {
                id: RunnerId::new("runner.container")?,
                revision: Revision::new(1)?,
                backends: BTreeSet::from([RunnerBackend::Container]),
                repository_programs: BTreeMap::new(),
                backend_guarantees: BTreeMap::from([(
                    RunnerBackend::Container,
                    guarantees.clone(),
                )]),
                maximum_timeout: DurationMillis::new(30_000)?,
                maximum_output_bytes: PositiveCount::new(1_024)?,
                maximum_concurrency: PositiveCount::ONE,
            },
        )?;
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let source = root.join("source");
        let target = source.join("target");
        let output = root.join("output");
        let protected = root.join("protected");
        fs::create_dir_all(&target)?;
        fs::write(target.join("program.txt"), b"approved input")?;
        fs::create_dir(&output)?;
        fs::create_dir(&protected)?;
        let source_digest = crate::capture_worker_source_digest(&source)?;
        let bindings =
            InvocationBindings::new(target, r#"{"test":"one"}"#, output.join("result.json"))?;
        let authority = ContainerAuthority {
            available: true,
            images: BTreeMap::from([(image, digest)]),
            enforceable_guarantees: guarantees,
            runtime_configuration_digest: Sha256Digest::hash_content(b"runtime"),
            worker_roots: Some(WorkerRootAuthority {
                source_root: source,
                source_digest,
                output_root: output,
                protected_roots: BTreeSet::from([protected]),
            }),
        };
        Ok(Fixture {
            _directory: directory,
            runner,
            bindings,
            authority,
        })
    }

    #[test]
    fn exact_image_runtime_and_guarantees_produce_a_plan() -> Result<(), Box<dyn Error>> {
        let Fixture {
            _directory,
            runner,
            bindings,
            authority,
        } = fixture()?;
        // These fixture directories are ordinary writable ones. This test checks
        // the plan shape using the exact captured digest, separately from host admission.
        let verify_fixture = |roots: &WorkerRootAuthority, target: &Path, result: &Path| {
            crate::worker_roots::verify_roots(
                roots,
                target,
                result,
                crate::capture_worker_source_digest,
            )
        };
        let plan = prepare_container_plan(&runner, &bindings, &authority, verify_fixture)?;
        assert_eq!(plan.argv(), [r#"{"test":"one"}"#]);
        assert_eq!(plan.guarantees().len(), 4);
        assert_eq!(plan.cwd(), bindings.target_root());
        fs::write(bindings.target_root().join("program.txt"), b"mutated input")?;
        assert_eq!(
            prepare_container_plan(&runner, &bindings, &authority, verify_fixture),
            Err(ContainerError::WorkerRoots(WorkerRootError::SourceChanged))
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn source_tree_identity_changes_with_file_and_directory_modes() -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let Fixture {
            _directory,
            bindings,
            authority,
            ..
        } = fixture()?;
        let source = &authority
            .worker_roots
            .as_ref()
            .ok_or("fixture source root")?
            .source_root;
        let original = crate::capture_worker_source_digest(source)?;
        let file = bindings.target_root().join("program.txt");
        let mode = fs::metadata(&file)?.mode();
        fs::set_permissions(&file, fs::Permissions::from_mode(mode ^ 0o040))?;
        assert_ne!(crate::capture_worker_source_digest(source)?, original);
        fs::set_permissions(&file, fs::Permissions::from_mode(mode & 0o7777))?;
        assert_eq!(crate::capture_worker_source_digest(source)?, original);
        let mode = fs::metadata(bindings.target_root())?.mode();
        fs::set_permissions(
            bindings.target_root(),
            fs::Permissions::from_mode((mode & 0o7777) ^ 0o010),
        )?;
        assert_ne!(crate::capture_worker_source_digest(source)?, original);
        Ok(())
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn native_read_only_source_prepares_against_the_actual_mount() -> Result<(), Box<dyn Error>> {
        let Fixture {
            _directory,
            runner,
            mut authority,
            ..
        } = fixture()?;
        // A small installed system resource tree lets the production admission
        // path check a sealed volume without mounting or modifying the host.
        let source =
            Path::new("/System/Library/CoreServices/Finder.app/Contents/Resources/en.lproj")
                .canonicalize()?;
        let roots = authority.worker_roots.as_mut().ok_or("fixture roots")?;
        roots.source_digest = crate::capture_worker_source_digest(&source)?;
        roots.source_root = source.clone();
        let bindings = InvocationBindings::new(
            source.clone(),
            r#"{"test":"one"}"#,
            roots.output_root.join("result.json"),
        )?;
        let plan = prepare_container_execution(&runner, &bindings, &authority)?;
        assert_eq!(plan.worker_roots().source(), source);
        assert_eq!(plan.cwd(), source);
        assert_ne!(plan.worker_roots().source(), plan.worker_roots().output());
        Ok(())
    }

    #[test]
    fn unavailable_floating_or_unsupported_configuration_never_falls_back()
    -> Result<(), Box<dyn Error>> {
        let Fixture {
            _directory,
            runner,
            bindings,
            mut authority,
        } = fixture()?;
        let exact = authority.clone();
        authority.available = false;
        assert_eq!(
            prepare_container_execution(&runner, &bindings, &authority),
            Err(ContainerError::Unavailable)
        );
        let mut authority = exact.clone();
        authority.images.clear();
        assert_eq!(
            prepare_container_execution(&runner, &bindings, &authority),
            Err(ContainerError::ImageNotAuthorized)
        );
        let mut authority = exact.clone();
        authority
            .enforceable_guarantees
            .remove(&RunnerGuarantee::NetworkDenied);
        assert_eq!(
            prepare_container_execution(&runner, &bindings, &authority),
            Err(ContainerError::GuaranteeNotEnforceable)
        );
        assert_eq!(
            prepare_container_execution(&runner, &bindings, &exact),
            Err(ContainerError::WorkerRoots(WorkerRootError::MutableSource))
        );
        let mut absent = exact.clone();
        absent.worker_roots = None;
        assert_eq!(
            prepare_container_execution(&runner, &bindings, &absent),
            Err(ContainerError::WorkerRootsUnavailable)
        );
        let mut overlapping = exact;
        let roots = overlapping.worker_roots.as_mut().ok_or("fixture roots")?;
        roots.protected_roots.insert(roots.output_root.clone());
        assert_eq!(
            prepare_container_execution(&runner, &bindings, &overlapping),
            Err(ContainerError::WorkerRoots(WorkerRootError::Overlap))
        );
        Ok(())
    }
}
