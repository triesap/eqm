//! Local no-clobber installation and its native durability barrier.

use super::{StageError, StagedEvidenceObject, read_bounded_using, retains_name};
use crate::storage::{StoreRootError, StoreRoots, retention::PublicationPin};
use eqm_domain::{RawEvidenceObject, RawObjectDigest, Sha256Digest};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat, fstat, fsync, openat, statat};
use rustix::io::Errno;
use rustix::process::geteuid;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs::{File, Metadata};
use std::io;
use std::num::NonZeroUsize;
use std::os::unix::fs::{FileExt, MetadataExt};

/// An original could not be installed and qualified for later indexing.
#[derive(Debug)]
pub enum InstallError {
    /// The retained staged original failed revalidation.
    Stage(StageError),
    /// The store's directory namespace no longer matches its retained handles.
    Store(StoreRootError),
    /// The staging name no longer identifies its retained original.
    StageNameChanged,
    /// The installation path requires a cross-device operation.
    CrossDevice,
    /// The host volume or descriptor namespace lacks safe atomic publication.
    UnsupportedPublication,
    /// The installed name is unsafe or changed during qualification.
    UnsafeEntry,
    /// Bytes under this raw identity differ from the staged original.
    Collision,
    /// The existing entry exceeds the exact original's comparison budget.
    ExistingTooLarge,
    /// The native durability operation failed.
    Synchronize(io::Error),
    /// An installation filesystem operation failed.
    Io(io::Error),
}

impl Display for InstallError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stage(error) => write!(formatter, "staged evidence is unavailable: {error}"),
            Self::Store(error) => write!(formatter, "publication store is unavailable: {error}"),
            Self::StageNameChanged => formatter.write_str("staged evidence name has changed"),
            Self::CrossDevice => formatter.write_str("publication directories span devices"),
            Self::UnsupportedPublication => {
                formatter.write_str("host cannot publish an object from its retained descriptor")
            }
            Self::UnsafeEntry => formatter.write_str("installed evidence entry is unsafe"),
            Self::Collision => formatter.write_str("raw evidence identity collision"),
            Self::ExistingTooLarge => {
                formatter.write_str("existing object exceeds comparison limit")
            }
            Self::Synchronize(error) => write!(formatter, "object synchronization failed: {error}"),
            Self::Io(error) => write!(formatter, "object installation failed: {error}"),
        }
    }
}

impl Error for InstallError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Stage(error) => Some(error),
            Self::Store(error) => Some(error),
            Self::Synchronize(error) | Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// A raw object installed and synchronized in one exact store.
///
/// The handle establishes original-byte availability for later index
/// operations. It carries no semantic or independent verification authority.
/// One observation of an installed original's directory entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OriginalFingerprint {
    device: u64,
    inode: u64,
    length: u64,
    links: u64,
    mode: u32,
    changed: (i64, i64),
    modified: (i64, i64),
}

/// A durably installed original that stays tied to its retained store.
pub struct InstalledEvidenceObject<'a> {
    store: &'a StoreRoots,
    digest: RawObjectDigest,
    byte_len: NonZeroUsize,
    file: File,
    created: bool,
    _pin: PublicationPin,
}

impl<'a> InstalledEvidenceObject<'a> {
    /// Exact store in which these original bytes were installed.
    #[must_use]
    pub const fn store(&self) -> &'a StoreRoots {
        self.store
    }

    /// Raw identity of the exact original.
    #[must_use]
    pub const fn digest(&self) -> RawObjectDigest {
        self.digest
    }

    /// Exact byte length of the installed original.
    #[must_use]
    pub const fn byte_len(&self) -> NonZeroUsize {
        self.byte_len
    }

    /// Whether this call created the entry or verified an identical one.
    #[must_use]
    pub const fn created(&self) -> bool {
        self.created
    }

    /// Reads and verifies the original from the retained installed handle.
    pub fn read_original(&self) -> Result<RawEvidenceObject, InstallError> {
        let original = read_existing(&self.file, self.byte_len, true)?;
        if original.digest() == self.digest {
            Ok(original)
        } else {
            Err(InstallError::Collision)
        }
    }

    /// Observes the installed entry as it is now: identity, length, mode,
    /// link count and change and modification times. Comparing two
    /// fingerprints of the same entry detects any write, rename or permission
    /// change between them without reading the bytes again.
    pub(in crate::storage) fn fingerprint(&self) -> Result<OriginalFingerprint, InstallError> {
        let metadata = self.file.metadata().map_err(InstallError::Io)?;
        require_private_object(&metadata)?;
        Ok(OriginalFingerprint {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            links: metadata.nlink(),
            mode: metadata.mode(),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        })
    }

    /// Whether the installed entry is exactly as it was when `earlier` was
    /// observed. The published name is checked at the same time.
    pub(in crate::storage) fn is_unchanged(
        &self,
        earlier: OriginalFingerprint,
    ) -> Result<bool, InstallError> {
        self.check_published_name()?;
        Ok(self.fingerprint()? == earlier)
    }

    pub(in crate::storage) fn check_published_name(&self) -> Result<(), InstallError> {
        self.store
            .publication_parents()
            .map_err(InstallError::Store)?;
        let name = self.digest.to_string();
        if retains_name(&self.file, self.store.objects(), &name).map_err(filesystem_error)? {
            Ok(())
        } else {
            Err(InstallError::UnsafeEntry)
        }
    }
}

pub(in crate::storage) fn read_installed_original(
    store: &StoreRoots,
    digest: RawObjectDigest,
    length: NonZeroUsize,
) -> Result<RawEvidenceObject, InstallError> {
    read_installed_original_named(store, digest.as_digest(), length)
}

/// Reads an installed original whose stored name is the given digest. The
/// returned object's own digest must equal that name.
pub(in crate::storage) fn read_installed_original_named(
    store: &StoreRoots,
    digest: Sha256Digest,
    length: NonZeroUsize,
) -> Result<RawEvidenceObject, InstallError> {
    let name = digest.to_string();
    let file = open_named_original(store, &name)?;
    read_named_original(store, &file, &name, digest, length, true)
}

/// Checks the original within its length and returns the validated file state.
pub(in crate::storage) fn read_installed_original_with_exact_budget(
    store: &StoreRoots,
    digest: Sha256Digest,
    length: NonZeroUsize,
) -> Result<Stat, InstallError> {
    read_installed_original_observed(store, digest, length).map(|(_, state)| state)
}

/// Reads the exact verified bytes and the stable descriptor state of an original.
pub(in crate::storage) fn read_installed_original_observed(
    store: &StoreRoots,
    digest: Sha256Digest,
    length: NonZeroUsize,
) -> Result<(RawEvidenceObject, Stat), InstallError> {
    let name = digest.to_string();
    let file = open_named_original(store, &name)?;
    let before = fstat(&file).map_err(filesystem_error)?;
    let original = read_named_original(store, &file, &name, digest, length, false)?;
    let after = fstat(&file).map_err(filesystem_error)?;
    if !same_original_state(&before, &after) {
        return Err(InstallError::UnsafeEntry);
    }
    Ok((original, after))
}

pub(in crate::storage) fn same_original_state(left: &Stat, right: &Stat) -> bool {
    left.st_dev == right.st_dev
        && left.st_ino == right.st_ino
        && left.st_size == right.st_size
        && left.st_mode == right.st_mode
        && left.st_nlink == right.st_nlink
        && left.st_ctime == right.st_ctime
        && left.st_ctime_nsec == right.st_ctime_nsec
        && left.st_mtime == right.st_mtime
        && left.st_mtime_nsec == right.st_mtime_nsec
}

fn open_named_original(store: &StoreRoots, name: &str) -> Result<File, InstallError> {
    store.publication_parents().map_err(InstallError::Store)?;
    let file = open_existing(store.objects(), name)?;
    require_device(
        &file,
        store.objects().metadata().map_err(InstallError::Io)?.dev(),
    )?;
    Ok(file)
}

fn read_named_original(
    store: &StoreRoots,
    file: &File,
    name: &str,
    digest: Sha256Digest,
    length: NonZeroUsize,
    probe_end: bool,
) -> Result<RawEvidenceObject, InstallError> {
    let original = read_existing(file, length, probe_end)?;
    if original.digest().as_digest() != digest {
        return Err(InstallError::Collision);
    }
    store.publication_parents().map_err(InstallError::Store)?;
    if !retains_name(file, store.objects(), name).map_err(filesystem_error)? {
        return Err(InstallError::UnsafeEntry);
    }
    Ok(original)
}

fn filesystem_error(errno: Errno) -> InstallError {
    match errno {
        Errno::LOOP | Errno::NOTDIR | Errno::NOENT => InstallError::UnsafeEntry,
        Errno::XDEV => InstallError::CrossDevice,
        errno => InstallError::Io(errno.into()),
    }
}

fn open_existing(directory: &File, name: &str) -> Result<File, InstallError> {
    let named = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(filesystem_error)?;
    if FileType::from_raw_mode(named.st_mode) != FileType::RegularFile {
        return Err(InstallError::UnsafeEntry);
    }
    openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(filesystem_error)
}

fn read_existing(
    file: &File,
    limit: NonZeroUsize,
    probe_end: bool,
) -> Result<RawEvidenceObject, InstallError> {
    let properties = file.metadata().map_err(InstallError::Io)?;
    require_private_object(&properties)?;
    match properties.len().cmp(&(limit.get() as u64)) {
        std::cmp::Ordering::Greater => return Err(InstallError::ExistingTooLarge),
        std::cmp::Ordering::Less => return Err(InstallError::Collision),
        std::cmp::Ordering::Equal => {}
    }
    // Unlinking a completed staging name can change ctime without changing
    // the installed bytes. The read checks length and mtime on the same fd.
    let (original, after) =
        read_bounded_using(file, &properties, limit, probe_end, |file, buffer| {
            file.read_exact_at(buffer, 0)
        })
        .map_err(|error| match error {
            StageError::InputChanged => InstallError::UnsafeEntry,
            StageError::Io(error) => InstallError::Io(error),
            error => InstallError::Stage(error),
        })?;
    require_private_object(&after)?;
    Ok(original)
}

fn require_private_object(properties: &Metadata) -> Result<(), InstallError> {
    if properties.is_file()
        && properties.uid() == geteuid().as_raw()
        && properties.mode() & 0o777 == 0o400
    {
        Ok(())
    } else {
        Err(InstallError::UnsafeEntry)
    }
}

fn require_device(file: &File, expected: u64) -> Result<(), InstallError> {
    if file.metadata().map_err(InstallError::Io)?.dev() != expected {
        return Err(InstallError::CrossDevice);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn publish_descriptor(file: &File, directory: &File, name: &str) -> Result<bool, InstallError> {
    use rustix::fs::{CloneFlags, fclonefileat};
    match fclonefileat(file, directory, name, CloneFlags::NOOWNERCOPY) {
        Ok(()) => Ok(true),
        Err(Errno::EXIST) => Ok(false),
        Err(Errno::NOTSUP | Errno::NOSYS) => Err(InstallError::UnsupportedPublication),
        Err(error) => Err(filesystem_error(error)),
    }
}

#[cfg(target_os = "linux")]
fn publish_descriptor(file: &File, directory: &File, name: &str) -> Result<bool, InstallError> {
    use rustix::fs::{PROC_SUPER_MAGIC, fstatfs, linkat, open};
    use std::os::fd::AsRawFd;

    let fds = open(
        "/proc/self/fd",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| InstallError::UnsupportedPublication)?;
    if fstatfs(&fds).map_err(filesystem_error)?.f_type != PROC_SUPER_MAGIC {
        return Err(InstallError::UnsupportedPublication);
    }
    let key = file.as_raw_fd().to_string();
    let from_proc = statat(&fds, key.as_str(), AtFlags::empty()).map_err(filesystem_error)?;
    let opened = file.metadata().map_err(InstallError::Io)?;
    if (from_proc.st_dev, from_proc.st_ino) != (opened.dev(), opened.ino()) {
        return Err(InstallError::UnsupportedPublication);
    }
    match linkat(&fds, key.as_str(), directory, name, AtFlags::SYMLINK_FOLLOW) {
        Ok(()) => Ok(true),
        Err(Errno::EXIST) => Ok(false),
        Err(error) => Err(filesystem_error(error)),
    }
}

fn sync_file(file: &File) -> Result<(), InstallError> {
    #[cfg(target_os = "macos")]
    let result = rustix::fs::fcntl_fullfsync(file);
    #[cfg(target_os = "linux")]
    let result = fsync(file);
    result.map_err(|error| InstallError::Synchronize(error.into()))
}

fn sync_publication(file: &File, directories: &[&File]) -> Result<(), InstallError> {
    fsync(file).map_err(|error| InstallError::Synchronize(error.into()))?;
    for directory in directories {
        fsync(*directory).map_err(|error| InstallError::Synchronize(error.into()))?;
    }
    #[cfg(target_os = "macos")]
    sync_file(file)?;
    Ok(())
}

/// Installs an original under its raw identity without replacing an entry.
///
/// A competing identical install is accepted after exact comparison and
/// synchronization. A failed durability barrier may leave an unindexed
/// object for recovery. Only success supplies an installed handle.
pub fn install_staged_evidence_object<'a>(
    staged: &StagedEvidenceObject<'a>,
) -> Result<InstalledEvidenceObject<'a>, InstallError> {
    prepare_install(staged)?.finish()
}

struct PreparedInstall<'stage, 'store> {
    staged: &'stage StagedEvidenceObject<'store>,
    expected: RawEvidenceObject,
    directories: Vec<&'store File>,
    device: u64,
}

fn require_staging_name(staged: &StagedEvidenceObject<'_>) -> Result<(), InstallError> {
    let stage = &staged.staging;
    if !retains_name(&stage.file, stage.directory, &stage.name).map_err(filesystem_error)? {
        return Err(InstallError::StageNameChanged);
    }
    Ok(())
}

fn prepare_install<'stage, 'store>(
    staged: &'stage StagedEvidenceObject<'store>,
) -> Result<PreparedInstall<'stage, 'store>, InstallError> {
    let store = staged.store;
    let stage = &staged.staging;
    require_private_object(&stage.file.metadata().map_err(InstallError::Io)?)?;
    let expected = staged.read_original().map_err(InstallError::Stage)?;
    let mut directories = vec![store.objects(), store.root()];
    directories.extend(store.publication_parents().map_err(InstallError::Store)?);
    let device = stage.file.metadata().map_err(InstallError::Io)?.dev();
    for directory in &directories {
        require_device(directory, device)?;
    }
    sync_file(&stage.file)?;
    store.publication_parents().map_err(InstallError::Store)?;
    require_staging_name(staged)?;
    Ok(PreparedInstall {
        staged,
        expected,
        directories,
        device,
    })
}

impl<'store> PreparedInstall<'_, 'store> {
    fn finish(self) -> Result<InstalledEvidenceObject<'store>, InstallError> {
        let staged = self.staged;
        let store = staged.store;
        store.publication_parents().map_err(InstallError::Store)?;
        require_staging_name(staged)?;
        let name = staged.digest.to_string();
        let created = publish_descriptor(&staged.staging.file, store.objects(), &name)?;
        let file = open_existing(store.objects(), &name)?;
        require_device(&file, self.device)?;
        let installed = read_existing(&file, staged.bytes, true)?;
        if installed.bytes() != self.expected.bytes() {
            return Err(InstallError::Collision);
        }
        sync_publication(&file, &self.directories)?;
        store.publication_parents().map_err(InstallError::Store)?;
        if !retains_name(&file, store.objects(), &name).map_err(filesystem_error)? {
            return Err(InstallError::UnsafeEntry);
        }
        Ok(InstalledEvidenceObject {
            store,
            digest: staged.digest,
            byte_len: staged.bytes,
            file,
            created,
            _pin: staged.pin.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{StoreLocation, initialize_store_roots, stage_evidence_object};
    use std::fs;

    #[test]
    fn replacement_after_preflight_leaves_digest_clear_and_retry_succeeds()
    -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let repository = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &repository,
        })?;
        let source = repository.join("input-fixture");
        let original = b"checked original";
        fs::write(&source, original)?;
        let input = File::open(source)?;
        let budget = NonZeroUsize::new(original.len()).ok_or("fixture limit")?;
        let staged = stage_evidence_object(&store, &input, budget)?;
        let prepared = prepare_install(&staged)?;
        let named = repository
            .join(".eqm/store/staging")
            .join(&staged.staging.name);
        let digest_path = repository
            .join(".eqm/store/objects")
            .join(staged.digest().to_string());
        let moved = repository.join("moved-fixture");
        fs::rename(&named, &moved)?;
        fs::write(&named, b"replacement")?;
        assert!(matches!(
            prepared.finish(),
            Err(InstallError::StageNameChanged)
        ));
        assert!(!digest_path.exists());
        assert_eq!(fs::read(&named)?, b"replacement");

        // Exercise the native primitive with the source name replaced. A
        // replacement after the final check cannot supply the cloned bytes.
        let probe = repository.join("native-probe");
        fs::create_dir(&probe)?;
        assert!(publish_descriptor(
            &staged.staging.file,
            &File::open(&probe)?,
            "object"
        )?);
        assert_eq!(fs::read(probe.join("object"))?, original);

        let restaged = stage_evidence_object(&store, &input, budget)?;
        let result = install_staged_evidence_object(&restaged)?;
        assert!(result.created());
        assert_eq!(fs::read(&digest_path)?, original);
        assert_eq!(fs::read(named)?, b"replacement");
        Ok(())
    }

    #[test]
    fn reopened_file_requires_the_publication_device() -> Result<(), Box<dyn Error>> {
        let file = tempfile::tempfile()?;
        let device = file.metadata()?.dev();
        assert!(require_device(&file, device).is_ok());
        assert!(matches!(
            require_device(&file, device ^ 1),
            Err(InstallError::CrossDevice)
        ));
        Ok(())
    }
}
