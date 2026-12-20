//! Bounded read capabilities for the immutable evidence store.
//!
//! The index supplies references at one generation. The object store supplies
//! original bytes by raw identity. Admission and verification consume those
//! bytes through separate capabilities.

use crate::EvidenceReadRequest;
use eqm_domain::{
    EvidenceLineage, EvidenceSubject, MAX_RAW_EVIDENCE_BYTES, RawEvidenceObject, RawObjectDigest,
    SemanticEvidenceDigest,
};
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroUsize;

mod roots;
pub(crate) use roots::create_verification_stage;
pub use roots::{
    ReadOnlyStore, StoreLocation, StoreRootError, StoreRoots, initialize_store_roots,
    open_read_only_store,
};
pub mod sqlite;

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod retention;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use retention::{PublicationPinError, StoreReclamationGuard};

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
mod objects;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub use objects::{
    InstallError, InstalledEvidenceObject, StageError, StagedEvidenceObject,
    install_staged_evidence_object, stage_evidence_object,
};

/// A store lookup could not return complete available material.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageError {
    /// The index or object store could not be read.
    Unavailable,
    /// This snapshot has no reference for the exact attempt.
    MissingAttempt,
    /// A referenced immutable object is absent.
    MissingObject(RawObjectDigest),
    /// An object did not match its expected raw identity.
    CorruptObject(RawObjectDigest),
    /// The index retained contradictory semantic identities for the attempt.
    AttemptConflict,
    /// The complete lookup would exceed its record or byte budget.
    LimitExceeded,
}

impl Display for StorageError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("evidence store is unavailable"),
            Self::MissingAttempt => formatter.write_str("evidence attempt is absent"),
            Self::MissingObject(digest) => write!(formatter, "evidence object {digest} is absent"),
            Self::CorruptObject(digest) => {
                write!(
                    formatter,
                    "evidence object does not match raw identity {digest}"
                )
            }
            Self::AttemptConflict => {
                formatter.write_str("evidence attempt has conflicting assertions")
            }
            Self::LimitExceeded => formatter.write_str("evidence store read limit exceeded"),
        }
    }
}

impl Error for StorageError {}

/// One immutable original referenced by an index entry.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct IndexedEvidenceReference {
    /// Raw digest of the retained original bytes.
    pub raw: RawObjectDigest,
    /// Stored semantic identity claim, subject to independent admission.
    pub semantic: SemanticEvidenceDigest,
}

/// One exact attempt lookup and its independent record and byte budgets.
pub struct StoredAttemptRequest<'a> {
    /// Exact repository, scope, commit, build and target configuration.
    pub subject: &'a EvidenceSubject,
    /// Exact plan, campaign, run, case and attempt.
    pub lineage: &'a EvidenceLineage,
    /// Bound on the number of distinct indexed references.
    pub references: EvidenceReadRequest,
    /// Cumulative bound on original bytes returned by this lookup.
    pub bytes: NonZeroUsize,
}

/// Reads exact originals without exposing a path or arbitrary filesystem API.
pub trait ImmutableObjectReader {
    /// Reads one object, enforcing the requested bound before allocation.
    /// Missing, corrupt or over-limit objects must return their typed error.
    fn read_object(
        &self,
        digest: RawObjectDigest,
        limit: NonZeroUsize,
    ) -> Result<RawEvidenceObject, StorageError>;
}

/// An index capability that opens a consistent, bounded read view.
pub trait EvidenceIndexReader {
    /// The underlying snapshot may borrow the index for its lifetime.
    type Snapshot<'a>: EvidenceReadSnapshot
    where
        Self: 'a;

    /// Opens one coherent generation without exposing write operations.
    fn read_snapshot(&mut self) -> Result<Self::Snapshot<'_>, StorageError>;
}

/// A read-only view of one committed index generation.
pub trait EvidenceReadSnapshot {
    /// Generation captured atomically with the snapshot, local to this store.
    fn generation(&self) -> u64;

    /// Returns the complete set of references to the exact attempt.
    ///
    /// The provider applies the record limit while retrieving the set and
    /// returns `LimitExceeded` if it would otherwise omit any reference.
    fn attempt_references(
        &self,
        request: &StoredAttemptRequest<'_>,
    ) -> Result<BTreeSet<IndexedEvidenceReference>, StorageError>;
}

/// Available originals alongside the reference asserted by the index.
#[derive(Debug, Eq, PartialEq)]
pub struct StoredEvidenceAttempt {
    generation: u64,
    indexed_semantic: SemanticEvidenceDigest,
    originals: Vec<RawEvidenceObject>,
}

impl StoredEvidenceAttempt {
    /// Generation in which the references were read.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Single semantic claim associated with the attempt in the index.
    #[must_use]
    pub const fn indexed_semantic(&self) -> SemanticEvidenceDigest {
        self.indexed_semantic
    }

    /// All originals in raw-identity order.
    #[must_use]
    pub fn originals(&self) -> &[RawEvidenceObject] {
        &self.originals
    }
}

/// Reads a complete attempt from one snapshot, preserving alternate originals.
///
/// Competing semantic references fail before objects are read. Every returned
/// object's raw identity and the cumulative bound are checked independently
/// of the provider. The result carries bytes and an index claim only.
pub fn read_stored_attempt(
    snapshot: &impl EvidenceReadSnapshot,
    objects: &impl ImmutableObjectReader,
    request: &StoredAttemptRequest<'_>,
) -> Result<StoredEvidenceAttempt, StorageError> {
    let references = snapshot.attempt_references(request)?;
    if references.len() > request.references.limit() {
        return Err(StorageError::LimitExceeded);
    }
    let semantic = references
        .first()
        .ok_or(StorageError::MissingAttempt)?
        .semantic;
    if references
        .iter()
        .any(|reference| reference.semantic != semantic)
    {
        return Err(StorageError::AttemptConflict);
    }
    let mut remaining = request.bytes.get();
    let mut originals = Vec::with_capacity(references.len());
    for reference in references {
        let limit = NonZeroUsize::new(remaining.min(MAX_RAW_EVIDENCE_BYTES))
            .ok_or(StorageError::LimitExceeded)?;
        let original = objects.read_object(reference.raw, limit)?;
        let length = original.bytes().len();
        if length > limit.get() {
            return Err(StorageError::LimitExceeded);
        }
        if original.digest() != reference.raw {
            return Err(StorageError::CorruptObject(reference.raw));
        }
        remaining -= length;
        originals.push(original);
    }
    Ok(StoredEvidenceAttempt {
        generation: snapshot.generation(),
        indexed_semantic: semantic,
        originals,
    })
}
