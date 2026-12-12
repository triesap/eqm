//! Synthetic native fixtures for first-use storage confinement.

#![cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]

use eqm_application::storage::{StoreLocation, StoreRootError, StoreRoots, initialize_store_roots};
use std::error::Error;
use std::fs::{self, File, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::sync::Barrier;
use std::thread;

fn identify(directory: &File) -> std::io::Result<(u64, u64)> {
    let props = directory.metadata()?;
    assert!(props.is_dir());
    assert_eq!(props.mode() & 0o777, 0o700);
    Ok((props.dev(), props.ino()))
}

fn identities(roots: &StoreRoots) -> std::io::Result<[(u64, u64); 4]> {
    Ok([
        identify(roots.root())?,
        identify(roots.staging())?,
        identify(roots.objects())?,
        identify(roots.index())?,
    ])
}

fn separate_fixture_uid() -> u32 {
    if rustix::process::geteuid().as_raw() == 1 {
        2
    } else {
        1
    }
}

fn check_concurrent<'a>(
    location: impl Fn() -> StoreLocation<'a> + Sync,
) -> Result<(), Box<dyn Error>> {
    let barrier = Barrier::new(8);
    let outcomes = thread::scope(|scope| {
        (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    initialize_store_roots(location())
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|thread| Ok(thread.join().map_err(|_| "initializer panicked")??))
            .collect::<Result<Vec<_>, Box<dyn Error>>>()
    })?;
    let expected = identities(&initialize_store_roots(location())?)?;
    for outcome in outcomes {
        assert_eq!(identities(&outcome)?, expected);
    }
    Ok(())
}

#[test]
fn concurrent_first_initialization_reuses_private_directories() -> Result<(), Box<dyn Error>> {
    let fixture = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let repository = fixture.path().canonicalize()?;
    check_concurrent(|| StoreLocation::Development {
        repository: &repository,
    })?;
    assert!(repository.join(".eqm/store/index").is_dir());
    let candidate = repository.join("candidate");
    fs::create_dir(&candidate)?;
    let protected = repository.join("protected");
    check_concurrent(|| StoreLocation::Protected {
        directory: &protected,
        candidate_repository: &candidate,
        worker_writable_roots: &[],
        worker_uid: separate_fixture_uid(),
    })?;
    assert!(protected.join("index").is_dir());
    Ok(())
}

#[test]
fn unsafe_components_fail_before_creating_other_children() -> Result<(), Box<dyn Error>> {
    let fixture = tempfile::tempdir()?;
    let base = fixture.path().canonicalize()?;
    let repository = base.join("repository");
    let sibling = base.join("outside");
    fs::create_dir(&repository)?;
    fs::create_dir(&sibling)?;
    let alias = base.join("alias");
    symlink(&repository, &alias)?;
    let initialize =
        |repository: &Path| initialize_store_roots(StoreLocation::Development { repository });
    assert!(matches!(
        initialize(&alias),
        Err(StoreRootError::UnsafeDirectory)
    ));
    assert!(!repository.join(".eqm").exists());
    symlink(&sibling, repository.join(".eqm"))?;
    assert!(matches!(
        initialize(&repository),
        Err(StoreRootError::UnsafeDirectory)
    ));
    assert!(!sibling.join("store").exists());

    let other_repository = base.join("other_repository");
    let store = other_repository.join(".eqm/store");
    fs::create_dir_all(&store)?;
    fs::set_permissions(&store, Permissions::from_mode(0o700))?;
    let index = store.join("index");
    fs::write(&index, b"wrong type")?;
    assert!(matches!(
        initialize(&other_repository),
        Err(StoreRootError::UnsafeDirectory)
    ));
    assert!(!store.join("staging").exists());
    assert!(!store.join("objects").exists());
    assert_eq!(fs::read(index)?, b"wrong type");
    Ok(())
}

#[test]
fn protected_roots_exclude_worker_writes_and_hold_original_handles() -> Result<(), Box<dyn Error>> {
    let fixture = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let base = fixture.path().canonicalize()?;
    let candidate = base.join("candidate");
    let worker_output = base.join("worker_output");
    fs::create_dir(&candidate)?;
    fs::create_dir(&worker_output)?;
    let writable = [&*worker_output];
    let initialize = |directory: &Path| {
        initialize_store_roots(StoreLocation::Protected {
            directory,
            candidate_repository: &candidate,
            worker_writable_roots: &writable,
            worker_uid: separate_fixture_uid(),
        })
    };
    for root in [
        candidate.join("store"),
        worker_output.join("store"),
        worker_output.clone(),
    ] {
        assert!(matches!(
            initialize(&root),
            Err(StoreRootError::CandidateWritable)
        ));
        assert!(!root.join("staging").exists());
    }
    let protected = base.join("protected");
    let opened = initialize(&protected)?;
    let original = identify(opened.objects())?;
    let objects = protected.join("objects");
    let displaced = protected.join("displaced");
    fs::rename(&objects, &displaced)?;
    symlink(&candidate, &objects)?;
    assert_eq!(identify(opened.objects())?, original);
    assert_eq!(identify(&File::open(displaced)?)?, original);
    assert!(matches!(
        initialize(&protected),
        Err(StoreRootError::UnsafeDirectory)
    ));
    assert!(!candidate.join("index").exists());
    Ok(())
}

#[test]
fn protected_initialization_rejects_unseparated_workers_and_writable_ancestors()
-> Result<(), Box<dyn Error>> {
    let fixture = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let base = fixture.path().canonicalize()?;
    let candidate = base.join("candidate");
    fs::create_dir(&candidate)?;
    let initialize = |directory: &Path, worker_uid| {
        initialize_store_roots(StoreLocation::Protected {
            directory,
            candidate_repository: &candidate,
            worker_writable_roots: &[],
            worker_uid,
        })
    };
    let selected = base.join("uncreated");
    for uid in [0, rustix::process::geteuid().as_raw()] {
        assert!(matches!(
            initialize(&selected, uid),
            Err(StoreRootError::UnseparatedWorker)
        ));
        assert!(!selected.exists());
    }
    let unsafe_parent = base.join("unsafe_parent");
    fs::create_dir(&unsafe_parent)?;
    fs::set_permissions(&unsafe_parent, Permissions::from_mode(0o777))?;
    let selected = unsafe_parent.join("uncreated");
    assert!(matches!(
        initialize(&selected, separate_fixture_uid()),
        Err(StoreRootError::UnsafeDirectory)
    ));
    assert!(!selected.exists());
    Ok(())
}
