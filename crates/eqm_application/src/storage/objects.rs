//! Bounded staging of exact immutable originals.

use super::{PublicationPinError, StoreRoots, retention::PublicationPin};
use eqm_domain::{MAX_RAW_EVIDENCE_BYTES, RawEvidenceObject, RawObjectDigest};
use rustix::fs::{AtFlags, Mode, OFlags, fchmod, fstat, openat, statat, unlinkat};
use rustix::io::Errno;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs::{File, Metadata};
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::os::unix::fs::{FileExt, MetadataExt};

mod install;
pub(in crate::storage) use install::OriginalFingerprint;
pub use install::{InstallError, InstalledEvidenceObject, install_staged_evidence_object};
pub(in crate::storage) use install::{read_installed_original, read_installed_original_named};
pub(in crate::storage) use install::{
    read_installed_original_observed, read_installed_original_with_exact_budget,
    same_original_state,
};

/// Bounded staging or validation failed before object publication.
#[derive(Debug)]
pub enum StageError {
    /// Reclamation exclusion prevented a live acquisition pin.
    PublicationPin(PublicationPinError),
    /// The input handle does not name a regular file.
    NotRegular,
    /// The handle contains no evidence bytes.
    Empty,
    /// Reading the original would exceed the explicit or protocol bound.
    LimitExceeded,
    /// The input's length or modification metadata changed during the read.
    InputChanged,
    /// The staging write did not retain the complete expected length.
    ShortWrite,
    /// The staged original no longer has its retained raw identity.
    StagedObjectChanged,
    /// A temporary name could not be generated.
    Entropy,
    /// An input or staging operation failed.
    Io(io::Error),
}

impl Display for StageError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::PublicationPin(error) => {
                write!(formatter, "cannot protect staged original: {error}")
            }
            Self::NotRegular => formatter.write_str("evidence input is not a regular file"),
            Self::Empty => formatter.write_str("evidence input is empty"),
            Self::LimitExceeded => formatter.write_str("evidence input exceeds its byte limit"),
            Self::InputChanged => formatter.write_str("evidence input changed during staging"),
            Self::ShortWrite => formatter.write_str("staging write was incomplete"),
            Self::StagedObjectChanged => formatter.write_str("staged evidence identity changed"),
            Self::Entropy => formatter.write_str("staging name could not be generated"),
            Self::Io(error) => write!(formatter, "evidence staging operation failed: {error}"),
        }
    }
}

impl Error for StageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PublicationPin(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

struct StagingFile<'a> {
    directory: &'a File,
    name: String,
    file: File,
}

impl StagingFile<'_> {
    fn create(directory: &File) -> Result<StagingFile<'_>, StageError> {
        let nonce = getrandom::u64().map_err(|_| StageError::Entropy)?;
        let name = format!("stage-{nonce:016x}");
        let file = openat(
            directory,
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )
        .map(File::from)
        .map_err(|error| StageError::Io(error.into()))?;
        Ok(StagingFile {
            directory,
            name,
            file,
        })
    }
}

impl Drop for StagingFile<'_> {
    fn drop(&mut self) {
        if matches!(
            retains_name(&self.file, self.directory, &self.name),
            Ok(true)
        ) {
            let _ = unlinkat(self.directory, self.name.as_str(), AtFlags::empty());
        }
    }
}

fn retains_name(file: &File, directory: &File, name: &str) -> Result<bool, Errno> {
    let opened = fstat(file)?;
    match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(named) => Ok((opened.st_dev, opened.st_ino) == (named.st_dev, named.st_ino)),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(error),
    }
}

/// One exact staged original with a retained file and directory handle.
///
/// Its lifetime ties the reserved name to the store. Dropping the object
/// attempts cleanup of its own entry. Staging alone grants no index or
/// verification authority.
pub struct StagedEvidenceObject<'a> {
    store: &'a StoreRoots,
    staging: StagingFile<'a>,
    digest: RawObjectDigest,
    bytes: NonZeroUsize,
    pin: PublicationPin,
}

impl StagedEvidenceObject<'_> {
    /// Digest computed over the retained exact original bytes.
    #[must_use]
    pub const fn digest(&self) -> RawObjectDigest {
        self.digest
    }

    /// Byte length of the staged original.
    #[must_use]
    pub const fn byte_len(&self) -> NonZeroUsize {
        self.bytes
    }

    /// Returns the exact original from its retained handle after rechecking
    /// the byte count and raw digest.
    pub fn read_original(&self) -> Result<RawEvidenceObject, StageError> {
        let file = &self.staging.file;
        let before = file.metadata().map_err(StageError::Io)?;
        if before.len() != self.bytes.get() as u64 {
            return Err(StageError::StagedObjectChanged);
        }
        let (original, _) = read_bounded(file, &before, self.bytes)?;
        if original.digest() == self.digest {
            Ok(original)
        } else {
            Err(StageError::StagedObjectChanged)
        }
    }
}

/// Stages exact evidence bytes from an already opened regular file.
///
/// The size check precedes allocation. The input handle's cursor is preserved.
/// The name is created only inside the retained staging directory. Both object
/// publication and index insertion require subsequent operations.
pub fn stage_evidence_object<'a>(
    store: &'a StoreRoots,
    input: &File,
    limit: NonZeroUsize,
) -> Result<StagedEvidenceObject<'a>, StageError> {
    let before = input.metadata().map_err(StageError::Io)?;
    stage_checked(store, input, &before, limit, File::write_all)
}

fn read_checked(
    input: &File,
    before: &Metadata,
    limit: NonZeroUsize,
) -> Result<RawEvidenceObject, StageError> {
    let (original, after) = read_bounded(input, before, limit)?;
    if (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec()) {
        return Err(StageError::InputChanged);
    }
    Ok(original)
}

fn read_bounded(
    input: &File,
    before: &Metadata,
    limit: NonZeroUsize,
) -> Result<(RawEvidenceObject, Metadata), StageError> {
    read_bounded_using(input, before, limit, true, |file, buffer| {
        file.read_exact_at(buffer, 0)
    })
}

fn read_bounded_using(
    input: &File,
    before: &Metadata,
    limit: NonZeroUsize,
    probe_end: bool,
    read_exact: impl FnOnce(&File, &mut [u8]) -> io::Result<()>,
) -> Result<(RawEvidenceObject, Metadata), StageError> {
    if !before.is_file() {
        return Err(StageError::NotRegular);
    }
    let length = usize::try_from(before.len()).map_err(|_| StageError::LimitExceeded)?;
    if length == 0 {
        return Err(StageError::Empty);
    }
    if length > limit.get().min(MAX_RAW_EVIDENCE_BYTES) {
        return Err(StageError::LimitExceeded);
    }
    let mut bytes = vec![0; length];
    read_exact(input, &mut bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            StageError::InputChanged
        } else {
            StageError::Io(error)
        }
    })?;
    let mut extra = [0];
    if probe_end
        && input
            .read_at(&mut extra, before.len())
            .map_err(StageError::Io)?
            != 0
    {
        return Err(StageError::InputChanged);
    }
    let after = input.metadata().map_err(StageError::Io)?;
    if before.len() != after.len()
        || before.modified().map_err(StageError::Io)? != after.modified().map_err(StageError::Io)?
    {
        return Err(StageError::InputChanged);
    }
    let original = RawEvidenceObject::new(bytes).map_err(|_| StageError::LimitExceeded)?;
    Ok((original, after))
}

#[cfg(test)]
#[test]
fn exact_read_budget_detects_growth_via_metadata() -> Result<(), Box<dyn Error>> {
    let mut file = tempfile::tempfile()?;
    file.write_all(b"original")?;
    let before = file.metadata()?;
    let mut writer = file.try_clone()?;
    let budget = NonZeroUsize::new(8).ok_or("fixture byte limit")?;
    let result = read_bounded_using(&file, &before, budget, false, |reader, buffer| {
        assert_eq!(buffer.len(), budget.get());
        writer.write_all(b"x")?;
        reader.read_exact_at(buffer, 0)
    });
    assert!(matches!(result, Err(StageError::InputChanged)));
    assert_eq!(file.metadata()?.len(), 9);
    Ok(())
}

fn stage_checked<'a>(
    store: &'a StoreRoots,
    input: &File,
    before: &Metadata,
    limit: NonZeroUsize,
    write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
) -> Result<StagedEvidenceObject<'a>, StageError> {
    let original = read_checked(input, before, limit)?;
    stage_original(store, &original, write)
}

pub(in crate::storage) fn stage_retained_bytes<'a>(
    store: &'a StoreRoots,
    bytes: &[u8],
) -> Result<StagedEvidenceObject<'a>, StageError> {
    if bytes.is_empty() {
        return Err(StageError::Empty);
    }
    if bytes.len() > MAX_RAW_EVIDENCE_BYTES {
        return Err(StageError::LimitExceeded);
    }
    let original = RawEvidenceObject::new(bytes.to_vec()).map_err(|_| StageError::LimitExceeded)?;
    stage_original(store, &original, File::write_all)
}

fn stage_original<'a>(
    store: &'a StoreRoots,
    original: &RawEvidenceObject,
    write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
) -> Result<StagedEvidenceObject<'a>, StageError> {
    let bytes = NonZeroUsize::new(original.bytes().len()).ok_or(StageError::Empty)?;
    let pin = PublicationPin::acquire(store).map_err(StageError::PublicationPin)?;
    let mut staging = StagingFile::create(store.staging())?;
    write(&mut staging.file, original.bytes()).map_err(StageError::Io)?;
    if staging.file.metadata().map_err(StageError::Io)?.len() != bytes.get() as u64 {
        return Err(StageError::ShortWrite);
    }
    fchmod(&staging.file, Mode::RUSR).map_err(|error| StageError::Io(error.into()))?;
    Ok(StagedEvidenceObject {
        store,
        staging,
        digest: original.digest(),
        bytes,
        pin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{StoreLocation, initialize_store_roots};
    use std::fs;
    use std::io::{Seek, SeekFrom};
    use std::path::PathBuf;

    struct Fixture {
        _directory: tempfile::TempDir,
        repository: PathBuf,
        store: StoreRoots,
    }

    impl Fixture {
        fn new() -> Result<Self, Box<dyn Error>> {
            let directory = tempfile::tempdir()?;
            let repository = directory.path().canonicalize()?;
            let store = initialize_store_roots(StoreLocation::Development {
                repository: &repository,
            })?;
            Ok(Self {
                _directory: directory,
                repository,
                store,
            })
        }

        fn input(&self, contents: &[u8]) -> io::Result<File> {
            let path = self.repository.join("input");
            fs::write(&path, contents)?;
            File::options().read(true).write(true).open(path)
        }

        fn stage_path(&self) -> PathBuf {
            self.repository.join(".eqm/store/staging")
        }

        fn assert_unpublished(&self) -> io::Result<()> {
            for name in ["objects", "index"] {
                assert!(
                    fs::read_dir(self.repository.join(".eqm/store").join(name))?
                        .next()
                        .is_none()
                );
            }
            Ok(())
        }
    }

    #[test]
    fn staging_preserves_exact_bytes_and_input_cursor() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let bytes = b"{ \"result\": \"fixture\" }\n";
        let mut input = fixture.input(bytes)?;
        input.seek(SeekFrom::Start(2))?;
        let limit = NonZeroUsize::new(bytes.len()).ok_or("byte budget")?;
        let staged = stage_evidence_object(&fixture.store, &input, limit)?;
        assert_eq!(input.stream_position()?, 2);
        assert_eq!(staged.byte_len(), limit);
        assert_eq!(staged.digest(), RawObjectDigest::hash_content(bytes));
        assert_eq!(staged.read_original()?.bytes(), bytes);
        assert_eq!(staged.staging.file.metadata()?.mode() & 0o777, 0o400);
        fixture.assert_unpublished()?;
        drop(staged);
        assert!(fs::read_dir(fixture.stage_path())?.next().is_none());
        Ok(())
    }

    #[test]
    fn invalid_and_changing_inputs_leave_no_staged_object() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let regular = fixture.input(b"original")?;
        let tiny = NonZeroUsize::MIN;
        assert!(matches!(
            stage_evidence_object(&fixture.store, &regular, tiny),
            Err(StageError::LimitExceeded)
        ));
        let directory = File::open(&fixture.repository)?;
        assert!(matches!(
            stage_evidence_object(&fixture.store, &directory, tiny),
            Err(StageError::NotRegular)
        ));
        let before = regular.metadata()?;
        regular.set_len(12)?;
        let budget = NonZeroUsize::new(MAX_RAW_EVIDENCE_BYTES).ok_or("protocol limit")?;
        assert!(matches!(
            stage_checked(&fixture.store, &regular, &before, budget, File::write_all),
            Err(StageError::InputChanged)
        ));
        let before = regular.metadata()?;
        regular.set_len(2)?;
        assert!(matches!(
            stage_checked(&fixture.store, &regular, &before, budget, File::write_all),
            Err(StageError::InputChanged)
        ));
        regular.set_len(MAX_RAW_EVIDENCE_BYTES as u64 + 1)?;
        assert!(matches!(
            stage_evidence_object(&fixture.store, &regular, NonZeroUsize::MAX),
            Err(StageError::LimitExceeded)
        ));
        assert!(fs::read_dir(fixture.stage_path())?.next().is_none());
        fixture.assert_unpublished()?;
        Ok(())
    }

    #[test]
    fn short_write_removes_its_entry_and_leaves_nothing_published() -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let input = fixture.input(b"full input")?;
        let before = input.metadata()?;
        let limit = NonZeroUsize::new(10).ok_or("byte budget")?;
        assert!(matches!(
            stage_checked(
                &fixture.store,
                &input,
                &before,
                limit,
                |destination, bytes| { destination.write_all(&bytes[..1]) }
            ),
            Err(StageError::ShortWrite)
        ));
        assert!(fs::read_dir(fixture.stage_path())?.next().is_none());
        fixture.assert_unpublished()?;
        Ok(())
    }

    #[test]
    fn replacing_the_stage_name_preserves_the_other_entry_and_original_handle()
    -> Result<(), Box<dyn Error>> {
        let fixture = Fixture::new()?;
        let bytes = b"original";
        let input = fixture.input(bytes)?;
        let limit = NonZeroUsize::new(bytes.len()).ok_or("byte budget")?;
        let staged = stage_evidence_object(&fixture.store, &input, limit)?;
        let named = fixture.stage_path().join(&staged.staging.name);
        let moved = fixture.stage_path().join("moved-fixture");
        fs::rename(&named, &moved)?;
        fs::write(&named, b"replacement")?;
        assert_eq!(staged.read_original()?.bytes(), bytes);
        drop(staged);
        assert_eq!(fs::read(named)?, b"replacement");
        assert_eq!(fs::read(moved)?, bytes);
        fixture.assert_unpublished()?;
        Ok(())
    }
}
