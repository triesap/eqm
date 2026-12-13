//! Native verification of object installation before index publication.

#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]

use eqm_application::storage::{
    InstallError, StagedEvidenceObject, StoreLocation, StoreRootError, StoreRoots,
    initialize_store_roots, install_staged_evidence_object, stage_evidence_object,
};
use eqm_domain::MAX_RAW_EVIDENCE_BYTES;
use std::error::Error;
use std::fs::{self, File, Permissions};
use std::num::NonZeroUsize;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::Barrier;
use std::thread;

struct Fixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    store: StoreRoots,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
        let root = directory.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        Ok(Self {
            _directory: directory,
            root,
            store,
        })
    }

    fn stage(&self, bytes: &[u8]) -> Result<StagedEvidenceObject<'_>, Box<dyn Error>> {
        let path = self.root.join("input");
        fs::write(&path, bytes)?;
        let limit = NonZeroUsize::new(bytes.len()).ok_or("fixture limit")?;
        Ok(stage_evidence_object(
            &self.store,
            &File::open(path)?,
            limit,
        )?)
    }

    fn directory(&self, name: &str) -> PathBuf {
        self.root.join(".eqm/store").join(name)
    }

    fn object(&self, staged: &StagedEvidenceObject<'_>) -> PathBuf {
        self.directory("objects").join(staged.digest().to_string())
    }

    fn assert_index_empty(&self) -> std::io::Result<()> {
        assert!(fs::read_dir(self.directory("index"))?.next().is_none());
        Ok(())
    }
}

#[test]
fn install_is_durable_and_identical_replay_is_idempotent() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let bytes = b"{ \"fixture\": [1, 2] }\n";
    let staged = fixture.stage(bytes)?;
    let path = fixture.object(&staged);
    let installed = install_staged_evidence_object(&staged)?;
    assert!(installed.created());
    assert!(std::ptr::eq(installed.store(), &fixture.store));
    assert_eq!(installed.digest(), staged.digest());
    assert_eq!(installed.byte_len(), staged.byte_len());
    assert_eq!(installed.read_original()?.bytes(), bytes);
    drop(staged);
    assert!(fs::read_dir(fixture.directory("staging"))?.next().is_none());
    assert_eq!(fs::read(path)?, bytes);

    let reopened = initialize_store_roots(StoreLocation::Development {
        repository: &fixture.root,
    })?;
    let input = File::open(fixture.root.join("input"))?;
    let staged = stage_evidence_object(&reopened, &input, installed.byte_len())?;
    let replayed = install_staged_evidence_object(&staged)?;
    assert!(!replayed.created());
    assert_eq!(replayed.digest(), installed.digest());
    assert_eq!(replayed.read_original()?.bytes(), bytes);
    assert_eq!(fs::read_dir(fixture.directory("objects"))?.count(), 1);
    fixture.assert_index_empty()?;
    Ok(())
}

#[test]
fn conflicting_large_and_unsafe_existing_entries_are_preserved() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let staged = fixture.stage(b"exact")?;
    let path = fixture.object(&staged);
    fs::write(&path, b"other")?;
    fs::set_permissions(&path, Permissions::from_mode(0o400))?;
    assert!(matches!(
        install_staged_evidence_object(&staged),
        Err(InstallError::Collision)
    ));
    assert_eq!(fs::read(&path)?, b"other");
    fs::remove_file(&path)?;

    let oversized = File::create(&path)?;
    oversized.set_len(MAX_RAW_EVIDENCE_BYTES as u64 + 1)?;
    oversized.set_permissions(Permissions::from_mode(0o400))?;
    assert!(matches!(
        install_staged_evidence_object(&staged),
        Err(InstallError::ExistingTooLarge)
    ));
    assert_eq!(
        oversized.metadata()?.len(),
        MAX_RAW_EVIDENCE_BYTES as u64 + 1
    );
    fs::remove_file(&path)?;
    symlink(fixture.root.join("input"), &path)?;
    assert!(matches!(
        install_staged_evidence_object(&staged),
        Err(InstallError::UnsafeEntry)
    ));
    assert!(fs::symlink_metadata(&path)?.is_symlink());
    assert_eq!(fs::read(fixture.root.join("input"))?, b"exact");
    fixture.assert_index_empty()?;
    Ok(())
}

#[test]
fn concurrent_identical_installers_publish_exactly_one_entry() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let bytes = b"shared original";
    let staged: Vec<_> = (0..8)
        .map(|_| fixture.stage(bytes))
        .collect::<Result<_, _>>()?;
    let barrier = &Barrier::new(staged.len());
    let installed = thread::scope(|scope| {
        staged
            .into_iter()
            .map(|object| {
                scope.spawn(move || {
                    barrier.wait();
                    install_staged_evidence_object(&object)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|thread| Ok(thread.join().map_err(|_| "installer panicked")??))
            .collect::<Result<Vec<_>, Box<dyn Error>>>()
    })?;
    assert_eq!(
        installed.iter().filter(|object| object.created()).count(),
        1
    );
    for object in installed {
        assert_eq!(object.read_original()?.bytes(), bytes);
    }
    assert_eq!(fs::read_dir(fixture.directory("objects"))?.count(), 1);
    fixture.assert_index_empty()?;
    Ok(())
}

#[test]
fn moved_staging_entries_and_object_directories_are_rejected() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let staged = fixture.stage(b"original")?;
    let name = fs::read_dir(fixture.directory("staging"))?
        .next()
        .ok_or("staging entry")??
        .path();
    let moved = fixture.root.join("moved_stage");
    fs::rename(&name, &moved)?;
    fs::write(&name, b"replacement")?;
    assert!(matches!(
        install_staged_evidence_object(&staged),
        Err(InstallError::StageNameChanged)
    ));
    assert_eq!(fs::read(&name)?, b"replacement");
    assert_eq!(fs::read(&moved)?, b"original");
    assert!(fs::read_dir(fixture.directory("objects"))?.next().is_none());
    drop(staged);

    let staged = fixture.stage(b"second")?;
    let object_directory = fixture.directory("objects");
    let old_directory = fixture.root.join("moved_objects");
    fs::rename(&object_directory, &old_directory)?;
    fs::create_dir(&object_directory)?;
    fs::set_permissions(&object_directory, Permissions::from_mode(0o700))?;
    assert!(matches!(
        install_staged_evidence_object(&staged),
        Err(InstallError::Store(StoreRootError::NamespaceChanged))
    ));
    assert!(fs::read_dir(&object_directory)?.next().is_none());
    assert!(fs::read_dir(&old_directory)?.next().is_none());
    fixture.assert_index_empty()?;
    Ok(())
}
