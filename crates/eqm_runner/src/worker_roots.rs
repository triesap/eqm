//! Verifies source and staging roots supplied by an independent worker operator.

use eqm_domain::{RepoPath, Sha256Digest};
use eqm_manifest::confined::{
    ConfinedFile, MAX_INGRESS_BATCH_BYTES, MAX_INGRESS_ENTRIES, directory_mount_is_read_only,
    directory_posix_identity, list_confined, require_writable_directory,
};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};

/// Independent approval for an immutable materialized source and private staging directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerRootAuthority {
    /// Canonical materialized source root, on a read-only mount.
    pub source_root: PathBuf,
    /// Exact digest of the approved materialized tree.
    pub source_digest: Sha256Digest,
    /// Canonical, dedicated, initially empty output directory.
    pub output_root: PathBuf,
    /// Canonical protected state roots, including the authoritative checkout.
    pub protected_roots: BTreeSet<PathBuf>,
}

/// Source and output coordinates verified for one isolated worker plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedWorkerRoots {
    source: PathBuf,
    output: PathBuf,
    source_digest: Sha256Digest,
}

impl VerifiedWorkerRoots {
    /// Canonical source directory to expose read-only to the worker.
    #[must_use]
    pub fn source(&self) -> &Path {
        &self.source
    }

    /// Exact materialized source identity checked at preparation.
    #[must_use]
    pub const fn source_digest(&self) -> Sha256Digest {
        self.source_digest
    }

    /// Canonical writable staging directory to expose to the worker.
    #[must_use]
    pub fn output(&self) -> &Path {
        &self.output
    }
}

/// A requested worker root failed the materialization or confinement check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkerRootError {
    /// A selected directory was absent, aliased, or outside its approved root.
    Path,
    /// A worker root intersects protected state or the other worker root.
    Overlap,
    /// No independent list of protected roots was supplied.
    MissingProtectedRoots,
    /// The source filesystem did not demonstrate a read-only mount.
    MutableSource,
    /// The output directory was read-only, populated, or otherwise unusable.
    OutputUnavailable,
    /// Source traversal exceeded its checked bounds or found unsafe content.
    InvalidSource,
    /// The prepared tree does not match the approved source digest.
    SourceChanged,
}

impl Display for WorkerRootError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl Error for WorkerRootError {}

/// Calculates a bounded source-tree identity for independent approval.
/// Capturing a digest does not establish that a mount is immutable.
pub fn capture_worker_source_digest(root: &Path) -> Result<Sha256Digest, WorkerRootError> {
    capture_source(root, false)
}

pub(crate) fn verify_worker_roots(
    authority: &WorkerRootAuthority,
    target: &Path,
    result: &Path,
) -> Result<VerifiedWorkerRoots, WorkerRootError> {
    verify_roots(authority, target, result, |root| capture_source(root, true))
}

pub(crate) fn verify_roots(
    authority: &WorkerRootAuthority,
    target: &Path,
    result: &Path,
    verify_source: impl FnOnce(&Path) -> Result<Sha256Digest, WorkerRootError>,
) -> Result<VerifiedWorkerRoots, WorkerRootError> {
    let source = &authority.source_root;
    let output = &authority.output_root;
    if authority.protected_roots.is_empty() {
        return Err(WorkerRootError::MissingProtectedRoots);
    }
    if [source.as_path(), output.as_path(), target]
        .into_iter()
        .any(|root| !exact_directory(root))
        || !target.starts_with(source)
        || result.parent() != Some(output)
        || result.file_name().is_none()
        || authority
            .protected_roots
            .iter()
            .any(|root| !exact_directory(root))
    {
        return Err(WorkerRootError::Path);
    }
    if overlap(source, output)? {
        return Err(WorkerRootError::Overlap);
    }
    for protected in &authority.protected_roots {
        if overlap(protected, source)? || overlap(protected, output)? {
            return Err(WorkerRootError::Overlap);
        }
    }
    if directory_mount_is_read_only(output).map_err(|_| WorkerRootError::OutputUnavailable)?
        || require_writable_directory(output).is_err()
        || list_confined(output, Path::new(""), 0).is_err()
    {
        return Err(WorkerRootError::OutputUnavailable);
    }
    let source_digest = verify_source(source)?;
    if source_digest != authority.source_digest {
        return Err(WorkerRootError::SourceChanged);
    }
    Ok(VerifiedWorkerRoots {
        source: source.clone(),
        output: output.clone(),
        source_digest,
    })
}

fn exact_directory(path: &Path) -> bool {
    path.is_absolute() && path.is_dir() && path.canonicalize().ok().as_deref() == Some(path)
}

fn overlap(left: &Path, right: &Path) -> Result<bool, WorkerRootError> {
    if left.starts_with(right) || right.starts_with(left) {
        return Ok(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        for (needle, tree) in [(left, right), (right, left)] {
            let needle = fs::metadata(needle).map_err(|_| WorkerRootError::Path)?;
            for ancestor in tree.ancestors() {
                let entry = fs::metadata(ancestor).map_err(|_| WorkerRootError::Path)?;
                if (entry.dev(), entry.ino()) == (needle.dev(), needle.ino()) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn capture_source(root: &Path, require_read_only: bool) -> Result<Sha256Digest, WorkerRootError> {
    if !exact_directory(root) {
        return Err(WorkerRootError::Path);
    }
    let mut directories = vec![PathBuf::new()];
    let mut entries = BTreeMap::new();
    let mut remaining_entries = MAX_INGRESS_ENTRIES;
    let mut remaining_bytes = MAX_INGRESS_BATCH_BYTES;
    while let Some(directory) = directories.pop() {
        if require_read_only
            && !directory_mount_is_read_only(&root.join(&directory))
                .map_err(|_| WorkerRootError::InvalidSource)?
        {
            return Err(WorkerRootError::MutableSource);
        }
        let permissions = directory_posix_identity(&root.join(&directory))
            .map_err(|_| WorkerRootError::InvalidSource)?;
        let directory_name = directory.to_str().ok_or(WorkerRootError::InvalidSource)?;
        entries.insert(directory_name.to_owned(), (permissions, None));
        let children = list_confined(root, &directory, remaining_entries)
            .map_err(|_| WorkerRootError::InvalidSource)?;
        remaining_entries -= children.len();
        for name in children {
            if name.to_str().is_some_and(|name| {
                name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".eqm")
            }) {
                return Err(WorkerRootError::InvalidSource);
            }
            let path = directory.join(name);
            let relative = path.to_str().ok_or(WorkerRootError::InvalidSource)?;
            let relative = RepoPath::new(relative).map_err(|_| WorkerRootError::InvalidSource)?;
            if fs::symlink_metadata(root.join(&path))
                .map_err(|_| WorkerRootError::InvalidSource)?
                .is_dir()
            {
                directories.push(path);
            } else {
                let file =
                    ConfinedFile::open(root, &path).map_err(|_| WorkerRootError::InvalidSource)?;
                if require_read_only
                    && !file
                        .mount_is_read_only()
                        .map_err(|_| WorkerRootError::InvalidSource)?
                {
                    return Err(WorkerRootError::MutableSource);
                }
                let permissions = file
                    .posix_identity()
                    .map_err(|_| WorkerRootError::InvalidSource)?;
                let bytes = file
                    .read(eqm_domain::MAX_RAW_EVIDENCE_BYTES, &mut remaining_bytes)
                    .map_err(|_| WorkerRootError::InvalidSource)?;
                let digest = Sha256Digest::hash_content(&bytes).to_string();
                entries.insert(relative.to_string(), (permissions, Some(digest)));
            }
        }
    }
    let projection = serde_json::to_vec(&("eqm:worker-source:v1", entries))
        .map_err(|_| WorkerRootError::InvalidSource)?;
    Ok(Sha256Digest::hash_content(&projection))
}
