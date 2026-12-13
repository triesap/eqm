//! Native exclusion between live publication handles and reclamation.

use super::{StoreRootError, StoreRoots};
use rustix::fd::OwnedFd;
use rustix::fs::{FlockOperation, Mode, OFlags, flock, fstat, openat};
use rustix::io::Errno;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::io;
use std::sync::Arc;

/// A retained store could not be pinned for publication or excluded for reclamation.
#[derive(Debug)]
pub enum PublicationPinError {
    /// The retained private namespace is no longer accessible.
    Store(StoreRootError),
    /// The reopened root does not identify the same directory.
    ChangedRoot,
    /// A live reader, acquisition or reclamation guard holds an incompatible pin.
    Busy,
    /// A native filesystem operation failed.
    Io(io::Error),
}

impl Display for PublicationPinError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "cannot pin retained store: {error}"),
            Self::ChangedRoot => formatter.write_str("store root changed during pin acquisition"),
            Self::Busy => formatter.write_str("evidence store has an incompatible live pin"),
            Self::Io(error) => write!(formatter, "cannot lock evidence store: {error}"),
        }
    }
}

impl Error for PublicationPinError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::ChangedRoot | Self::Busy => None,
        }
    }
}

#[derive(Debug)]
struct RetainedRootLock(OwnedFd);

impl Drop for RetainedRootLock {
    fn drop(&mut self) {
        // Unlock explicitly so an inherited copy cannot extend the pin.
        let _ = flock(&self.0, FlockOperation::Unlock);
    }
}

fn lock_root(
    store: &StoreRoots,
    operation: FlockOperation,
) -> Result<RetainedRootLock, PublicationPinError> {
    store
        .publication_parents()
        .map_err(PublicationPinError::Store)?;
    let io = |error: Errno| PublicationPinError::Io(error.into());
    let reopened = openat(
        store.root(),
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io)?;
    let expected = fstat(store.root()).map_err(io)?;
    let actual = fstat(&reopened).map_err(io)?;
    if (expected.st_dev, expected.st_ino) != (actual.st_dev, actual.st_ino) {
        return Err(PublicationPinError::ChangedRoot);
    }
    match flock(&reopened, operation) {
        Ok(()) => {}
        Err(Errno::WOULDBLOCK) => return Err(PublicationPinError::Busy),
        Err(error) => return Err(io(error)),
    }
    let lock = RetainedRootLock(reopened);
    store
        .publication_parents()
        .map_err(PublicationPinError::Store)?;
    Ok(lock)
}

/// Shared root ownership for a handle whose originals must stay available.
#[derive(Clone, Debug)]
pub(super) struct PublicationPin {
    _lock: Arc<RetainedRootLock>,
}

impl PublicationPin {
    pub(super) fn acquire(store: &StoreRoots) -> Result<Self, PublicationPinError> {
        Ok(Self {
            _lock: Arc::new(lock_root(store, FlockOperation::NonBlockingLockShared)?),
        })
    }
}

/// Native exclusion of live publication operations on one store.
///
/// Owning this guard permits inspection while live pins are excluded.
/// Durable holds, archive references and operator deletion policy are
/// separate prerequisites for reclaiming any file.
#[derive(Debug)]
pub struct StoreReclamationGuard<'a> {
    store: &'a StoreRoots,
    _lock: RetainedRootLock,
}

impl<'a> StoreReclamationGuard<'a> {
    pub(super) fn acquire(store: &'a StoreRoots) -> Result<Self, PublicationPinError> {
        Ok(Self {
            store,
            _lock: lock_root(store, FlockOperation::NonBlockingLockExclusive)?,
        })
    }

    /// The exact retained namespace from which live pins are excluded.
    #[must_use]
    pub const fn store(&self) -> &'a StoreRoots {
        self.store
    }
}
