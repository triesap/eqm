//! Explicit storage locations and retained directory handles.

use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs::File;
use std::io;
use std::path::Path;

/// Explicit host-selected location. Initialization checks filesystem
/// confinement. Worker mount authority comes from the host configuration.
pub enum StoreLocation<'a> {
    /// Development store under the selected checkout's `.eqm/store`.
    Development {
        /// Canonical absolute path of the existing repository.
        repository: &'a Path,
    },
    /// Separately configured directory for protected storage.
    Protected {
        /// Canonical absolute directory, whose parent must already exist.
        directory: &'a Path,
        /// Canonical absolute checkout that the candidate can modify.
        candidate_repository: &'a Path,
        /// Other existing writable roots declared by the host for the worker.
        worker_writable_roots: &'a [&'a Path],
        /// Effective UID assigned to the worker by the host. It must be
        /// distinct from the evaluator's UID and from root.
        worker_uid: u32,
    },
}

/// Initialization could not safely establish the requested directory layout.
#[derive(Debug)]
pub enum StoreRootError {
    /// This host does not support the allocated store initialization.
    UnsupportedHost,
    /// A supplied path lacks a canonical absolute directory coordinate.
    InvalidLocation,
    /// The store overlaps a configured candidate-writable directory.
    CandidateWritable,
    /// The worker identity shares or can override the evaluator's permissions.
    UnseparatedWorker,
    /// The selected directory path changed after it was opened.
    NamespaceChanged,
    /// A path component was a symlink, a non-directory, or could not be
    /// validated under the required ownership and permissions.
    UnsafeDirectory,
    /// An existing store directory is missing a required child.
    IncompleteLayout,
    /// A directory operation failed before initialization could complete.
    Io(io::Error),
}

impl Display for StoreRootError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedHost => formatter.write_str("evidence storage host is unsupported"),
            Self::InvalidLocation => formatter.write_str("invalid evidence store location"),
            Self::CandidateWritable => {
                formatter.write_str("protected store overlaps a writable root")
            }
            Self::UnseparatedWorker => {
                formatter.write_str("worker identity cannot be isolated from the store")
            }
            Self::NamespaceChanged => {
                formatter.write_str("evidence store directory moved during initialization")
            }
            Self::UnsafeDirectory => formatter.write_str("evidence storage directory is unsafe"),
            Self::IncompleteLayout => {
                formatter.write_str("existing evidence store layout is incomplete")
            }
            Self::Io(error) => write!(
                formatter,
                "evidence storage directory operation failed: {error}"
            ),
        }
    }
}

impl Error for StoreRootError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// Fixed directories opened and retained by the store initializer.
#[derive(Debug)]
pub struct StoreRoots {
    root: File,
    staging: File,
    objects: File,
    index: File,
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    publication: native::PublicationNamespace,
}

impl StoreRoots {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(super) fn development_repository(&self) -> Result<&Path, StoreRootError> {
        self.publication.check(self)?;
        self.publication
            .development_repository()
            .ok_or(StoreRootError::InvalidLocation)
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(super) fn publication_parents(&self) -> Result<&[File], StoreRootError> {
        self.publication.check(self)
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(super) fn index_directory(&self) -> Result<std::path::PathBuf, StoreRootError> {
        self.publication.check(self)?;
        Ok(self.publication.index_directory())
    }

    /// Retained handle for the store directory.
    #[must_use]
    pub const fn root(&self) -> &File {
        &self.root
    }

    /// Retained handle for private staging.
    #[must_use]
    pub const fn staging(&self) -> &File {
        &self.staging
    }

    /// Retained handle for immutable objects.
    #[must_use]
    pub const fn objects(&self) -> &File {
        &self.objects
    }

    /// Retained handle for the local index directory.
    #[must_use]
    pub const fn index(&self) -> &File {
        &self.index
    }
}

/// Initializes a fixed owner-private directory layout beneath the selected root.
pub fn initialize_store_roots(location: StoreLocation<'_>) -> Result<StoreRoots, StoreRootError> {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        native::open_layout(location, native::Access::Initialize)?
            .ok_or(StoreRootError::NamespaceChanged)
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        let _ = location;
        Err(StoreRootError::UnsupportedHost)
    }
}

/// Existing store layout with inspection access only.
///
/// ```compile_fail
/// use eqm_application::storage::{ReadOnlyStore, sqlite::StoreEvidenceIndex};
/// fn publish(store: &ReadOnlyStore) {
///     let _ = StoreEvidenceIndex::open(store);
/// }
/// ```
///
/// ```compile_fail
/// use eqm_application::{Capabilities, storage::ReadOnlyStore};
/// fn acquire(store: &ReadOnlyStore) {
///     let _ = Capabilities::new().with_executor(store);
/// }
/// ```
#[derive(Debug)]
pub struct ReadOnlyStore(
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(super) StoreRoots,
);

/// Checks the exact configured layout without creating directories.
/// Returns `None` when the store is absent and an error for an incomplete layout.
pub fn open_read_only_store(
    location: StoreLocation<'_>,
) -> Result<Option<ReadOnlyStore>, StoreRootError> {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        native::open_layout(location, native::Access::Existing)
            .map(|roots| roots.map(ReadOnlyStore))
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        let _ = location;
        Err(StoreRootError::UnsupportedHost)
    }
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod native;

pub(crate) fn create_verification_stage(
    repository: &Path,
    relative: &Path,
) -> Result<File, StoreRootError> {
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        native::create_verification_stage(repository, relative)
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        let _ = (repository, relative);
        Err(StoreRootError::UnsupportedHost)
    }
}
