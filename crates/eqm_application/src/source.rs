//! Repository identity normalization and exact source-tree provenance.
//!
//! DEV-007 S022 centralized the identity acquisition that was previously copied
//! across CLI commands. DEV-008 S022 defines a conservative, repository-wide
//! source inspection:
//!
//! - the **repository identity** is a canonical configured HTTPS URI derived
//!   from the authored `origin` remote. Supported encodings map deliberately to
//!   one canonical form; missing or unsupported remotes are errors rather than
//!   silently trusted strings.
//! - the **source-tree provenance** binds the inspected bytes: the exact `HEAD`
//!   commit plus whether the repository-wide inspection found any non-authorizing
//!   tracked, index, untracked or ignored content. Only untracked or ignored
//!   content below the reserved generated `.eqm/` output tree is neutral;
//!   tracked changes remain changes even inside that tree, and ignored content
//!   elsewhere is never permission to conceal source. Assume-unchanged and
//!   skip-worktree index flags are rejected because normal status can conceal
//!   modified bytes.
//!
//! The module is effectful (it invokes `git`) and therefore lives in the shared
//! `eqm_application` layer, not in `eqm_domain` or `eqm_engine`.

use crate::session::{PreparedSession, SessionRequest, prepare};
use eqm_domain::{
    EvidenceResultBuildError, RepoPath, RepositoryIdentity, Sha256Digest, SourceCommit,
};
use eqm_engine::AffectedFallbackReason;
use std::collections::BTreeSet;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt::{self, Display, Formatter};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Maximum nested populated-repository depth inspected below the owning root.
const MAX_NESTED_DEPTH: u32 = 16;
/// Maximum number of repositories inspected in one provenance pass.
const MAX_NESTED_REPOSITORIES: usize = 256;

/// Exact inspected source-tree provenance for one repository root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceProvenance {
    repository: RepositoryIdentity,
    source_commit: SourceCommit,
    dirty: bool,
}

impl SourceProvenance {
    /// Returns the normalized repository identity.
    #[must_use]
    pub const fn repository(&self) -> &RepositoryIdentity {
        &self.repository
    }

    /// Returns the exact inspected `HEAD` commit.
    #[must_use]
    pub const fn source_commit(&self) -> &SourceCommit {
        &self.source_commit
    }

    /// Returns whether the repository-wide inspection found any non-authorizing
    /// tracked, index, untracked or ignored content.
    #[must_use]
    pub const fn dirty(&self) -> bool {
        self.dirty
    }

    /// Returns whether the defined conservative source inspection passed.
    ///
    /// This is not a claim that every byte equals `HEAD`: it means the inspection
    /// observed no tracked/index change and no untracked or ignored content
    /// outside the reserved generated `.eqm/` output tree, and no concealed index
    /// entries. Races and the actual executed subject remain separate concerns
    /// owned by the later immutable-source/acquisition steps.
    #[must_use]
    pub const fn clean(&self) -> bool {
        !self.dirty
    }
}

/// Mutable development observations. These do not establish a clean working tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DevelopmentSource {
    repository: RepositoryIdentity,
    source_commit: SourceCommit,
    untracked_inputs: bool,
}

impl DevelopmentSource {
    /// Returns the observed repository identity.
    #[must_use]
    pub const fn repository(&self) -> &RepositoryIdentity {
        &self.repository
    }

    /// Returns the observed checkout commit without asserting working-tree equality.
    #[must_use]
    pub const fn source_commit(&self) -> &SourceCommit {
        &self.source_commit
    }

    /// Returns whether any observed untracked paths fell outside generated output.
    #[must_use]
    pub const fn untracked_inputs(&self) -> bool {
        self.untracked_inputs
    }

    /// Requires the same observed identity after execution and merges untracked observations.
    pub fn confirm(mut self, after: &Self) -> Result<Self, SourceProvenanceError> {
        if self.repository != after.repository || self.source_commit != after.source_commit {
            return Err(SourceProvenanceError::ExecutionSourceChanged);
        }
        self.untracked_inputs |= after.untracked_inputs;
        Ok(self)
    }
}

/// Source provenance acquisition or normalization failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceProvenanceError {
    /// The repository has no configured `origin` remote.
    MissingRemote,
    /// The remote encoding is not one of the deliberately supported forms.
    UnsupportedRemote,
    /// The normalized repository identity was invalid.
    Identity(EvidenceResultBuildError),
    /// The inspected `HEAD` was not a full object ID.
    Commit(EvidenceResultBuildError),
    /// The `git` executable could not be invoked.
    GitUnavailable,
    /// A `git` invocation did not succeed.
    GitFailed,
    /// A local Git inspection exceeded its bounded output allowance.
    GitOutputLimit,
    /// Materialized baseline paths or bytes differ from the pinned Git tree.
    GitArchiveMismatch,
    /// A tracked entry is marked assume-unchanged or skip-worktree, so normal
    /// status cannot authorize a clean provenance claim.
    ConcealedIndex,
    /// A populated nested repository could not be inspected (missing,
    /// uninitialized, not its own root, non-regular or failed Git).
    NestedUnavailable,
    /// A nested repository conceals modified bytes from normal status.
    NestedConcealed,
    /// A nested repository's `HEAD` does not match its declared Gitlink.
    NestedHeadMismatch,
    /// Nested repository traversal exceeded its bound or revisited a path.
    NestedLimit,
    /// The local repository identity or checkout commit changed during execution.
    ExecutionSourceChanged,
}

impl Display for SourceProvenanceError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingRemote => write!(formatter, "origin remote is not configured"),
            Self::UnsupportedRemote => write!(formatter, "origin remote encoding is unsupported"),
            Self::Identity(error) => write!(formatter, "repository identity is invalid: {error:?}"),
            Self::Commit(error) => write!(formatter, "source commit is invalid: {error:?}"),
            Self::GitUnavailable => write!(formatter, "git is unavailable"),
            Self::GitFailed => write!(formatter, "git inspection failed"),
            Self::GitOutputLimit => {
                write!(formatter, "git inspection exceeded its output allowance")
            }
            Self::GitArchiveMismatch => {
                write!(
                    formatter,
                    "materialized baseline differs from its pinned Git tree"
                )
            }
            Self::ConcealedIndex => {
                write!(
                    formatter,
                    "tracked entries conceal changes from normal status"
                )
            }
            Self::NestedUnavailable => {
                write!(formatter, "a nested repository could not be inspected")
            }
            Self::NestedConcealed => {
                write!(
                    formatter,
                    "a nested repository conceals changes from normal status"
                )
            }
            Self::NestedHeadMismatch => {
                write!(
                    formatter,
                    "a nested repository HEAD differs from its declared Gitlink"
                )
            }
            Self::NestedLimit => {
                write!(
                    formatter,
                    "nested repository traversal exceeded its bounded inspection"
                )
            }
            Self::ExecutionSourceChanged => formatter
                .write_str("development repository or checkout commit changed during execution"),
        }
    }
}

impl Error for SourceProvenanceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Identity(error) | Self::Commit(error) => Some(error),
            _ => None,
        }
    }
}

/// Normalizes one supported `origin` remote encoding into a canonical HTTPS
/// repository identity.
///
/// Supported forms (optionally with a trailing `.git` and/or `/`):
/// `https://host/path`, `ssh://git@host/path` and `git@host:path`. Missing or
/// other encodings (for example `git://`) are errors and are never trusted as a
/// repository identity without deliberate normalization.
pub fn normalize_repository_identity(
    remote: &str,
) -> Result<RepositoryIdentity, SourceProvenanceError> {
    let remote = remote.trim();
    if remote.is_empty() {
        return Err(SourceProvenanceError::MissingRemote);
    }
    let https = if let Some(rest) = remote.strip_prefix("https://") {
        format!("https://{rest}")
    } else if let Some(rest) = remote.strip_prefix("ssh://") {
        let rest = rest.strip_prefix("git@").unwrap_or(rest);
        format!("https://{rest}")
    } else if let Some(rest) = remote.strip_prefix("git@") {
        let (host, path) = rest
            .split_once(':')
            .ok_or(SourceProvenanceError::UnsupportedRemote)?;
        format!("https://{host}/{path}")
    } else {
        return Err(SourceProvenanceError::UnsupportedRemote);
    };
    let normalized = https
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .to_owned();
    normalized.parse().map_err(SourceProvenanceError::Identity)
}

fn git_stdout(root: &Path, arguments: &[&str]) -> Result<String, SourceProvenanceError> {
    let bytes = bounded_git_output(
        Command::new("git").args(arguments).current_dir(root),
        8 * 1024,
    )?;
    String::from_utf8(bytes)
        .map(|value| value.trim().to_owned())
        .map_err(|_| SourceProvenanceError::GitFailed)
}

/// Returns the normalized repository identity for one repository root.
pub fn repository_identity(root: &Path) -> Result<RepositoryIdentity, SourceProvenanceError> {
    let remote = git_stdout(root, &["remote", "get-url", "origin"])?;
    normalize_repository_identity(&remote)
}

/// Reads and validates the exact current commit of a repository.
pub fn source_commit(root: &Path) -> Result<SourceCommit, SourceProvenanceError> {
    git_stdout(root, &["rev-parse", "HEAD"])?
        .parse()
        .map_err(SourceProvenanceError::Commit)
}

fn git_bytes(
    root: &Path,
    arguments: &[&str],
    remaining: &mut usize,
) -> Result<Vec<u8>, SourceProvenanceError> {
    let bytes = bounded_git_output(
        Command::new("git").args(arguments).current_dir(root),
        *remaining,
    )?;
    *remaining -= bytes.len();
    Ok(bytes)
}

/// Returns whether any tracked entry is marked assume-unchanged or
/// skip-worktree, which conceals modified bytes from normal status.
fn concealed_entries_present(
    root: &Path,
    remaining: &mut usize,
) -> Result<bool, SourceProvenanceError> {
    let listing = git_bytes(root, &["ls-files", "-v", "-z"], remaining)?;
    Ok(index_listing_conceals_changes(&listing))
}

fn index_listing_conceals_changes(listing: &[u8]) -> bool {
    for entry in listing.split(|byte| *byte == 0) {
        let Some(tag) = entry.first() else {
            continue;
        };
        // `H` is a normal cached entry; `S` is skip-worktree and any lowercase
        // tag is assume-unchanged. Both conceal modified bytes from status.
        if *tag == b'S' || tag.is_ascii_lowercase() {
            return true;
        }
    }
    false
}

/// Returns whether one reported path is below the reserved generated output
/// tree `.eqm/`. `.eqm-other` and other prefixes are not the reserved tree.
fn is_reserved_output_path(path: &[u8]) -> bool {
    let path = path.strip_suffix(b"/").unwrap_or(path);
    path == b".eqm" || path.starts_with(b".eqm/")
}

/// Returns whether a NUL-delimited porcelain status has any non-authorizing
/// entry. Tracked/index changes (including renames and copies) are always dirty;
/// untracked and ignored entries are neutral only inside the reserved `.eqm/`
/// output tree of the owning inspected root (set `reserved`). A nested
/// repository has no reserved tree. A rename/copy record's extra original-path
/// field lacks the `XY ` prefix and is ignored by the status-code check.
fn status_has_dirty_content(status: &[u8], reserved: bool) -> bool {
    for token in status
        .split(|byte| *byte == 0)
        .filter(|token| !token.is_empty())
    {
        if token.len() < 3 || token[2] != b' ' {
            continue;
        }
        let (index, worktree) = (token[0], token[1]);
        let path = &token[3..];
        match (index, worktree) {
            (b'R', _) | (b'C', _) => return true,
            (b'?', b'?') | (b'!', b'!') => {
                if !(reserved && is_reserved_output_path(path)) {
                    return true;
                }
            }
            _ => return true,
        }
    }
    false
}

/// Returns the declared Gitlink entries (path plus recorded object id) in the
/// index of one repository root, parsed NUL-delimited so paths with spaces or
/// newlines cannot be misread.
fn gitlink_entries(
    root: &Path,
    remaining: &mut usize,
) -> Result<Vec<(PathBuf, String)>, SourceProvenanceError> {
    let listing = git_bytes(root, &["ls-files", "--stage", "-z"], remaining)?;
    let mut entries = Vec::new();
    for entry in listing
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let metadata = &entry[..tab];
        let path = &entry[tab + 1..];
        let mut fields = metadata.split(|byte| *byte == b' ');
        let Some(mode) = fields.next() else {
            continue;
        };
        if mode != b"160000" {
            continue;
        }
        let Some(object) = fields.next() else {
            continue;
        };
        let object = std::str::from_utf8(object)
            .map_err(|_| SourceProvenanceError::NestedUnavailable)?
            .to_owned();
        let path =
            std::str::from_utf8(path).map_err(|_| SourceProvenanceError::NestedUnavailable)?;
        entries.push((PathBuf::from(path), object));
    }
    Ok(entries)
}

/// Tracks canonicalized repository roots and the inspected-repository count so
/// traversal is bounded and cannot revisit or cycle.
struct InspectionState {
    visited: BTreeSet<PathBuf>,
    repositories: usize,
    remaining_bytes: usize,
}

impl Default for InspectionState {
    fn default() -> Self {
        Self {
            visited: BTreeSet::new(),
            repositories: 0,
            remaining_bytes: eqm_manifest::confined::MAX_INGRESS_BATCH_BYTES,
        }
    }
}

/// Resolves one declared Gitlink path to a canonical directory confined strictly
/// below the inspected canonical root.
///
/// Every path component below the inspected root must be a non-symlink
/// directory (the final entry included), the path may not escape through `..`,
/// and the canonicalized result must be a strict descendant of `canonical_root`.
/// This runs before any child `git` invocation, so a symlinked or replaced
/// ancestor cannot redirect nested inspection to an external repository.
fn confined_child(
    root: &Path,
    canonical_root: &Path,
    path: &Path,
) -> Result<PathBuf, SourceProvenanceError> {
    let mut current = root.to_path_buf();
    let mut seen = false;
    for component in path.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(SourceProvenanceError::NestedUnavailable);
        };
        seen = true;
        current.push(name);
        let metadata = std::fs::symlink_metadata(&current)
            .map_err(|_| SourceProvenanceError::NestedUnavailable)?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() || !file_type.is_dir() {
            return Err(SourceProvenanceError::NestedUnavailable);
        }
    }
    if !seen {
        return Err(SourceProvenanceError::NestedUnavailable);
    }
    let canonical_child = current
        .canonicalize()
        .map_err(|_| SourceProvenanceError::NestedUnavailable)?;
    if canonical_child == canonical_root || !canonical_child.starts_with(canonical_root) {
        return Err(SourceProvenanceError::NestedUnavailable);
    }
    Ok(canonical_child)
}

/// Inspects one repository root and every populated nested Gitlink recursively.
///
/// `reserved` is true only for the owning inspected root, whose untracked or
/// ignored generated `.eqm/` output is neutral; nested repositories have no
/// reserved path. Concealment, a child `HEAD` that differs from its declared
/// Gitlink, an unavailable/uninitialized child and any traversal bound are typed
/// unavailable inspections, never clean.
fn inspect_repository(
    root: &Path,
    reserved: bool,
    depth: u32,
    state: &mut InspectionState,
) -> Result<bool, SourceProvenanceError> {
    if depth > MAX_NESTED_DEPTH || state.repositories >= MAX_NESTED_REPOSITORIES {
        return Err(SourceProvenanceError::NestedLimit);
    }
    state.repositories += 1;
    let canonical_root = root
        .canonicalize()
        .map_err(|_| SourceProvenanceError::NestedUnavailable)?;
    if !state.visited.insert(canonical_root.clone()) {
        return Err(SourceProvenanceError::NestedLimit);
    }
    // Confine every declared Gitlink path strictly below the inspected root
    // before invoking parent status or any child Git. A symlinked or replaced
    // ancestor/final entry cannot then redirect nested inspection to an
    // external repository.
    let mut children = Vec::new();
    for (path, declared) in gitlink_entries(root, &mut state.remaining_bytes)? {
        let child = root.join(&path);
        let canonical_child = confined_child(root, &canonical_root, &path)?;
        children.push((child, declared, canonical_child));
    }
    if concealed_entries_present(root, &mut state.remaining_bytes)? {
        return Err(if depth == 0 {
            SourceProvenanceError::ConcealedIndex
        } else {
            SourceProvenanceError::NestedConcealed
        });
    }
    let status = git_bytes(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
            "--ignore-submodules=none",
        ],
        &mut state.remaining_bytes,
    )?;
    let mut dirty = status_has_dirty_content(&status, reserved);
    for (child, declared, canonical_child) in children {
        // A populated submodule is its own repository root; an empty or
        // uninitialized directory would otherwise resolve to the parent root.
        let top = git_stdout(&child, &["rev-parse", "--show-toplevel"])
            .map_err(|_| SourceProvenanceError::NestedUnavailable)?;
        let top = Path::new(&top)
            .canonicalize()
            .map_err(|_| SourceProvenanceError::NestedUnavailable)?;
        if top != canonical_child {
            return Err(SourceProvenanceError::NestedUnavailable);
        }
        let head = git_stdout(&child, &["rev-parse", "HEAD"])
            .map_err(|_| SourceProvenanceError::NestedUnavailable)?;
        if !head.eq_ignore_ascii_case(&declared) {
            return Err(SourceProvenanceError::NestedHeadMismatch);
        }
        if inspect_repository(&child, false, depth + 1, state)? {
            dirty = true;
        }
    }
    Ok(dirty)
}

/// Returns the exact inspected source-tree provenance for one repository root.
///
/// The inspection is repository-wide and conservative: it disables status
/// shortcuts (`--untracked-files=all`, `--ignored=matching`,
/// `--ignore-submodules=none`), parses NUL-delimited paths, recursively inspects
/// every populated nested Gitlink, rejects concealed index entries and treats
/// only untracked or ignored content below the owning root's `.eqm/` as neutral.
/// Missing or failed Git, unsupported identity, concealed entries, nested
/// concealment, Gitlink `HEAD` mismatch, unavailable nested inspection and
/// traversal bounds are typed errors that never default to clean. `dirty` is
/// true, and [`SourceProvenance::clean`] false, when any non-authorizing content
/// is present.
pub fn inspect_source_provenance(root: &Path) -> Result<SourceProvenance, SourceProvenanceError> {
    let repository = repository_identity(root)?;
    let source_commit = source_commit(root)?;
    let mut state = InspectionState::default();
    let dirty = inspect_repository(root, true, 0, &mut state)?;
    Ok(SourceProvenance {
        repository,
        source_commit,
        dirty,
    })
}

/// Captures only development observations using an independently selected Git.
/// Plumbing reads the origin, commit, and untracked names without inspecting
/// file content through status, configured filters, or a filesystem monitor.
pub fn inspect_development_source(
    root: &Path,
    git: &Path,
) -> Result<DevelopmentSource, SourceProvenanceError> {
    let (repository, source_commit) = inspect_development_identity(root, git)?;
    let names = development_git(
        git,
        root,
        &[
            "ls-files",
            "-z",
            "--others",
            "--directory",
            "--no-empty-directory",
        ],
        eqm_domain::MAX_RAW_EVIDENCE_BYTES,
    )?;
    let untracked_inputs = names
        .split(|byte| *byte == 0)
        .any(|entry| !entry.is_empty() && !entry.starts_with(b".eqm/"));
    Ok(DevelopmentSource {
        repository,
        source_commit,
        untracked_inputs,
    })
}

/// Captures the exact bounded tracked input bytes for a shareable native run.
/// Roots with external, unresolved or untracked inputs remain unshared.
pub(crate) fn native_batch_input_identity(
    root: &Path,
    git: &Path,
    commit: &SourceCommit,
) -> Option<Sha256Digest> {
    use eqm_manifest::confined::{ConfinedFile, MAX_INGRESS_BATCH_BYTES, MAX_INGRESS_ENTRIES};

    validate_development_git(git).ok()?;
    let indexed = || {
        development_git(
            git,
            root,
            &["--no-replace-objects", "ls-files", "--stage", "-z"],
            eqm_protocol::MAX_REPORT_JSON_BYTES,
        )
        .ok()
    };
    let untracked = || {
        development_git(
            git,
            root,
            &[
                "--no-replace-objects",
                "ls-files",
                "--others",
                "--exclude=/.eqm",
                "-z",
            ],
            eqm_protocol::MAX_REPORT_JSON_BYTES,
        )
        .ok()
    };
    let no_untracked = || {
        untracked().is_some_and(|names| {
            development_path_fields(&names)
                .is_ok_and(|mut fields| fields.all(is_reserved_output_path))
        })
    };
    if !no_untracked() {
        return None;
    }
    let index = indexed()?;
    let mut fingerprint = b"eqm:local-native-inputs:v1\0".to_vec();
    fingerprint.extend_from_slice(commit.as_str().as_bytes());
    fingerprint.extend_from_slice(Sha256Digest::hash_content(&index).as_bytes());
    let mut remaining = MAX_INGRESS_BATCH_BYTES;
    for (number, entry) in development_path_fields(&index).ok()?.enumerate() {
        if number >= MAX_INGRESS_ENTRIES {
            return None;
        }
        let (attributes, path) = std::str::from_utf8(entry).ok()?.split_once('\t')?;
        if !(attributes.starts_with("100644 ") || attributes.starts_with("100755 "))
            || !attributes.ends_with(" 0")
        {
            return None;
        }
        let path = RepoPath::new(path).ok()?;
        let file = ConfinedFile::open(root, Path::new(path.as_str())).ok()?;
        for field in file.posix_identity().ok()? {
            fingerprint.extend_from_slice(&field.to_be_bytes());
        }
        let bytes = file
            .read(eqm_domain::MAX_RAW_EVIDENCE_BYTES, &mut remaining)
            .ok()?;
        fingerprint.extend_from_slice(Sha256Digest::hash_content(&bytes).as_bytes());
    }
    let (_, after) = inspect_development_identity(root, git).ok()?;
    if &after != commit || indexed()? != index || !no_untracked() {
        return None;
    }
    Some(Sha256Digest::hash_content(&fingerprint))
}

/// Reads the local origin and HEAD through bounded, read-only Git plumbing.
pub fn inspect_development_identity(
    root: &Path,
    git: &Path,
) -> Result<(RepositoryIdentity, SourceCommit), SourceProvenanceError> {
    const IDENTITY_BYTES: usize = 8 * 1024;
    validate_development_git(git)?;
    let remote = development_git(
        git,
        root,
        &[
            "config",
            "--local",
            "--no-includes",
            "--get",
            "remote.origin.url",
        ],
        IDENTITY_BYTES,
    )?;
    let remote =
        std::str::from_utf8(&remote).map_err(|_| SourceProvenanceError::UnsupportedRemote)?;
    let repository = normalize_repository_identity(remote)?;
    let commit = development_git(
        git,
        root,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        IDENTITY_BYTES,
    )?;
    let commit = std::str::from_utf8(&commit).map_err(|_| SourceProvenanceError::GitFailed)?;
    let source_commit = commit
        .trim()
        .parse()
        .map_err(SourceProvenanceError::Commit)?;
    Ok((repository, source_commit))
}

fn validate_development_git(git: &Path) -> Result<(), SourceProvenanceError> {
    if !git.is_absolute() || git.canonicalize().ok().as_deref() != Some(git) || !git.is_file() {
        return Err(SourceProvenanceError::GitUnavailable);
    }
    Ok(())
}

/// Portable path coordinates and any uncertainty observed while reading changes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DevelopmentPathChanges {
    pub(crate) paths: BTreeSet<String>,
    pub(crate) fallback_reasons: BTreeSet<AffectedFallbackReason>,
    pub(crate) observation_digest: Option<Sha256Digest>,
}

impl From<BTreeSet<String>> for DevelopmentPathChanges {
    fn from(paths: BTreeSet<String>) -> Self {
        Self {
            paths,
            ..Self::default()
        }
    }
}

impl DevelopmentPathChanges {
    /// Returns the portable paths, including the old and new names of a move.
    #[must_use]
    pub const fn paths(&self) -> &BTreeSet<String> {
        &self.paths
    }

    /// Returns Git observations that require a conservative selection.
    #[must_use]
    pub const fn fallback_reasons(&self) -> &BTreeSet<AffectedFallbackReason> {
        &self.fallback_reasons
    }
}

/// Captures changed path names for callers that only need portable paths.
/// Affected selection should use [read_development_affected_changes].
pub fn read_development_affected_paths(
    root: &Path,
    git: &Path,
    baseline: &SourceCommit,
) -> Result<BTreeSet<String>, SourceProvenanceError> {
    let changes = read_development_affected_changes(root, git, baseline)?;
    if changes
        .fallback_reasons
        .contains(&AffectedFallbackReason::UnrepresentableGitPath)
    {
        return Err(SourceProvenanceError::GitFailed);
    }
    Ok(changes.paths)
}

/// Captures tracked and untracked changes since a pinned local commit.
/// The read uses bounded local Git plumbing with fetch and optional writes disabled.
pub fn read_development_affected_changes(
    root: &Path,
    git: &Path,
    baseline: &SourceCommit,
) -> Result<DevelopmentPathChanges, SourceProvenanceError> {
    validate_development_git(git)?;
    verify_exact_development_commit(root, git, baseline)?;
    let head = || {
        development_git(
            git,
            root,
            &[
                "--no-replace-objects",
                "rev-parse",
                "--verify",
                "HEAD^{commit}",
            ],
            128,
        )
    };
    let head_before = head()?;
    let check_index = || {
        let listing = development_git(
            git,
            root,
            &["--no-replace-objects", "ls-files", "-v", "-z"],
            eqm_protocol::MAX_REPORT_JSON_BYTES,
        )?;
        if index_listing_conceals_changes(&listing) {
            return Err(SourceProvenanceError::ConcealedIndex);
        }
        Ok(())
    };
    check_index()?;
    let tracked = development_git(
        git,
        root,
        &[
            "--no-replace-objects",
            "diff",
            "--name-status",
            // Separate deletions and additions preserve both sides of moves,
            // without relying on Git's similarity threshold or rename limit.
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            "-z",
            baseline.as_str(),
            "--",
        ],
        eqm_protocol::MAX_REPORT_JSON_BYTES,
    )?;
    let untracked = development_git(
        git,
        root,
        &[
            "--no-replace-objects",
            "ls-files",
            "--others",
            // Ignored local files can still be product inputs. Only the
            // workspace's reserved generated namespace is excluded.
            "--exclude=/.eqm",
            "-z",
        ],
        eqm_protocol::MAX_REPORT_JSON_BYTES.saturating_sub(tracked.len()),
    )?;
    if head()? != head_before {
        return Err(SourceProvenanceError::ExecutionSourceChanged);
    }
    check_index()?;
    let mut changes = classify_development_worktree_paths(root, &tracked, &untracked)?;
    let mut snapshot = b"eqm:development-affected-git-observation:v1\0".to_vec();
    snapshot.extend_from_slice(&(head_before.len() as u64).to_be_bytes());
    snapshot.extend_from_slice(&head_before);
    snapshot.extend_from_slice(&(tracked.len() as u64).to_be_bytes());
    snapshot.extend_from_slice(&tracked);
    for path in development_path_fields(&untracked)? {
        if !is_reserved_output_path(path) {
            snapshot.extend_from_slice(path);
            snapshot.push(0);
        }
    }
    changes.observation_digest = Some(Sha256Digest::hash_content(&snapshot));
    Ok(changes)
}

fn classify_development_worktree_paths(
    root: &Path,
    tracked: &[u8],
    untracked: &[u8],
) -> Result<DevelopmentPathChanges, SourceProvenanceError> {
    let worktree = root
        .canonicalize()
        .map_err(|_| SourceProvenanceError::GitFailed)?;
    classify_development_paths(tracked, untracked, |path| {
        eqm_manifest::confined::ConfinedFile::open(&worktree, Path::new(path.as_str())).is_ok()
    })
}

fn classify_development_paths(
    tracked: &[u8],
    untracked: &[u8],
    is_regular_file: impl Fn(&RepoPath) -> bool,
) -> Result<DevelopmentPathChanges, SourceProvenanceError> {
    use AffectedFallbackReason as Fallback;
    use SourceProvenanceError::GitFailed;

    let mut changes = DevelopmentPathChanges::default();
    let mut entries = development_path_fields(tracked)?;
    while let Some(status) = entries.next() {
        match status {
            b"A" | b"M" => {}
            b"D" => {
                changes
                    .fallback_reasons
                    .insert(Fallback::DeletedOrRenamedPath);
            }
            b"T" | b"U" | b"X" | b"B" => {
                changes
                    .fallback_reasons
                    .insert(Fallback::UnclassifiedGitChange);
            }
            _ => return Err(GitFailed),
        }
        let path = entries.next().ok_or(GitFailed)?;
        record_development_path(&mut changes, path, |path| {
            !matches!(status, b"A" | b"M") || is_regular_file(path)
        })?;
    }
    for path in development_path_fields(untracked)? {
        if is_reserved_output_path(path) {
            continue;
        }
        record_development_path(&mut changes, path, &is_regular_file)?;
    }
    Ok(changes)
}

fn development_path_fields(
    bytes: &[u8],
) -> Result<impl Iterator<Item = &[u8]>, SourceProvenanceError> {
    if !bytes.is_empty() && !bytes.ends_with(&[0]) {
        return Err(SourceProvenanceError::GitFailed);
    }
    Ok(bytes
        .split_inclusive(|byte| *byte == 0)
        .map(|field| &field[..field.len() - 1]))
}

fn record_development_path(
    changes: &mut DevelopmentPathChanges,
    path: &[u8],
    is_classified: impl FnOnce(&RepoPath) -> bool,
) -> Result<(), SourceProvenanceError> {
    if path.is_empty() {
        return Err(SourceProvenanceError::GitFailed);
    }
    match std::str::from_utf8(path)
        .ok()
        .and_then(|path| RepoPath::new(path).ok())
    {
        Some(path) => {
            if !is_classified(&path) {
                changes
                    .fallback_reasons
                    .insert(AffectedFallbackReason::UnclassifiedGitChange);
            }
            changes.paths.insert(path.to_string());
        }
        None => {
            changes
                .fallback_reasons
                .insert(AffectedFallbackReason::UnrepresentableGitPath);
        }
    }
    Ok(())
}

/// Writes a bounded local commit archive and returns the exact tree to verify after extraction.
pub fn write_development_commit_archive(
    root: &Path,
    git: &Path,
    commit: &SourceCommit,
    archive: &Path,
) -> Result<DevelopmentCommitTree, SourceProvenanceError> {
    write_development_archive(root, git, commit, archive, false)
}

/// Writes the exact baseline for affected analysis, including safely confined local names.
pub fn write_development_affected_commit_archive(
    root: &Path,
    git: &Path,
    commit: &SourceCommit,
    archive: &Path,
) -> Result<DevelopmentCommitTree, SourceProvenanceError> {
    write_development_archive(root, git, commit, archive, true)
}

fn write_development_archive(
    root: &Path,
    git: &Path,
    commit: &SourceCommit,
    archive: &Path,
    allow_local_names: bool,
) -> Result<DevelopmentCommitTree, SourceProvenanceError> {
    if !archive.is_absolute() {
        return Err(SourceProvenanceError::GitFailed);
    }
    let (contents, tree) = read_development_commit_archive(
        root,
        git,
        commit,
        eqm_manifest::confined::MAX_INGRESS_ENTRIES,
        eqm_manifest::confined::MAX_INGRESS_BATCH_BYTES,
        allow_local_names,
    )?;
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(archive)
        .and_then(|mut stream| stream.write_all(&contents))
        .map_err(|_| SourceProvenanceError::GitFailed)?;
    Ok(tree)
}

/// Loads a session from the exact verified bytes of a pinned local commit.
///
/// Affected queries can opt into confined local filenames when reading history.
pub fn prepare_development_commit_baseline(
    current: &PreparedSession,
    request: &SessionRequest,
    commit: &SourceCommit,
    allow_local_names: bool,
) -> Result<PreparedSession, Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let archive = temporary.path().join("repository.tar");
    let checkout = temporary.path().join("checkout");
    std::fs::create_dir(&checkout)?;
    let repository = current.repository_root();
    let git = Path::new("/usr/bin/git").canonicalize()?;
    let write_archive = if allow_local_names {
        write_development_affected_commit_archive
    } else {
        write_development_commit_archive
    };
    let tree = write_archive(repository, &git, commit, &archive)?;
    let extracted = Command::new("/usr/bin/tar")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(&checkout)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !extracted.success() {
        return Err("commit archive extraction failed".into());
    }
    tree.verify_staging(repository, &git, &checkout)?;
    std::fs::create_dir(checkout.join(".git"))?;
    Ok(prepare(request, &checkout)?)
}

/// The pinned paths and object IDs that a baseline staging tree must match.
pub struct DevelopmentCommitTree(Vec<CommitTreeEntry>);

struct CommitTreeEntry {
    mode: Box<str>,
    object: Box<str>,
    path: PathBuf,
}

impl DevelopmentCommitTree {
    /// Checks extracted entry types and raw bytes against the pinned tree.
    pub fn verify_staging(
        &self,
        root: &Path,
        git: &Path,
        staging: &Path,
    ) -> Result<(), SourceProvenanceError> {
        use SourceProvenanceError::GitArchiveMismatch;
        validate_development_git(git)?;
        self.verify_staging_paths(staging)?;
        let mut files = Vec::new();
        for entry in &self.0 {
            let path = staging.join(&entry.path);
            let kind = std::fs::symlink_metadata(&path)
                .map_err(|_| GitArchiveMismatch)?
                .file_type();
            match entry.mode.as_ref() {
                "040000" | "160000" if kind.is_dir() => {}
                "100644" | "100755" if kind.is_file() => files.push((entry, path)),
                "120000" if kind.is_symlink() => {
                    let link = std::fs::read_link(&path).map_err(|_| GitArchiveMismatch)?;
                    let actual = link.as_os_str().as_encoded_bytes();
                    let expected = development_git(
                        git,
                        root,
                        &["--no-replace-objects", "cat-file", "blob", &entry.object],
                        actual.len(),
                    )?;
                    if actual != expected {
                        return Err(GitArchiveMismatch);
                    }
                }
                _ => return Err(GitArchiveMismatch),
            }
        }
        for batch in files.chunks(32) {
            let mut arguments = ["--no-replace-objects", "hash-object", "--no-filters", "--"]
                .map(OsStr::new)
                .to_vec();
            for (_, path) in batch {
                arguments.push(path.as_os_str());
            }
            let measured = development_git(git, root, &arguments, batch.len() * 65)?;
            let measured = std::str::from_utf8(&measured).map_err(|_| GitArchiveMismatch)?;
            if !measured
                .lines()
                .eq(batch.iter().map(|(entry, _)| entry.object.as_ref()))
            {
                return Err(GitArchiveMismatch);
            }
        }
        Ok(())
    }

    fn verify_staging_paths(&self, staging: &Path) -> Result<(), SourceProvenanceError> {
        use SourceProvenanceError::GitArchiveMismatch;
        let mut remaining: BTreeSet<_> = self.0.iter().map(|entry| entry.path.as_path()).collect();
        if remaining.len() != self.0.len() {
            return Err(GitArchiveMismatch);
        }
        let mut directories = vec![staging.to_path_buf()];
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(directory).map_err(|_| GitArchiveMismatch)? {
                let entry = entry.map_err(|_| GitArchiveMismatch)?;
                let path = entry.path();
                let relative = path.strip_prefix(staging).map_err(|_| GitArchiveMismatch)?;
                if !remaining.remove(relative) {
                    return Err(GitArchiveMismatch);
                }
                if entry.file_type().map_err(|_| GitArchiveMismatch)?.is_dir() {
                    directories.push(path);
                }
            }
        }
        if !remaining.is_empty() {
            return Err(GitArchiveMismatch);
        }
        Ok(())
    }
}

fn read_development_commit_archive(
    root: &Path,
    git: &Path,
    commit: &SourceCommit,
    maximum_entries: usize,
    maximum_archive_bytes: usize,
    allow_local_names: bool,
) -> Result<(Vec<u8>, DevelopmentCommitTree), SourceProvenanceError> {
    validate_development_git(git)?;
    verify_exact_development_commit(root, git, commit)?;
    let entries = development_git(
        git,
        root,
        &[
            "--no-replace-objects",
            "ls-tree",
            "--full-tree",
            "-r",
            "-t",
            "-z",
            commit.as_str(),
        ],
        eqm_protocol::MAX_REPORT_JSON_BYTES,
    )?;
    if entries.iter().filter(|byte| **byte == 0).count() > maximum_entries {
        return Err(SourceProvenanceError::GitOutputLimit);
    }
    let tree = development_path_fields(&entries)?
        .map(|entry| {
            use SourceProvenanceError::GitFailed;
            let separator = entry
                .iter()
                .position(|byte| *byte == b'\t')
                .ok_or(GitFailed)?;
            let object_info = std::str::from_utf8(&entry[..separator]).map_err(|_| GitFailed)?;
            let (mode, type_and_object) = object_info.split_once(' ').ok_or(GitFailed)?;
            let (_, object) = type_and_object.split_once(' ').ok_or(GitFailed)?;
            let path = commit_staging_path(&entry[separator + 1..], allow_local_names)?;
            Ok(CommitTreeEntry {
                mode: mode.into(),
                object: object.into(),
                path,
            })
        })
        .collect::<Result<_, SourceProvenanceError>>()?;
    let bytes = development_git(
        git,
        root,
        &[
            "--no-replace-objects",
            "archive",
            "--format=tar",
            commit.as_str(),
        ],
        maximum_archive_bytes,
    )?;
    Ok((bytes, DevelopmentCommitTree(tree)))
}

fn verify_exact_development_commit(
    root: &Path,
    git: &Path,
    commit: &SourceCommit,
) -> Result<(), SourceProvenanceError> {
    let reference = format!("{}^{{commit}}", commit.as_str());
    let resolved = development_git(
        git,
        root,
        &[
            "--no-replace-objects",
            "rev-parse",
            "--verify",
            "--end-of-options",
            &reference,
        ],
        128,
    )?;
    if resolved.strip_suffix(b"\n") != Some(commit.as_str().as_bytes()) {
        return Err(SourceProvenanceError::GitFailed);
    }
    Ok(())
}

fn commit_staging_path(
    raw: &[u8],
    allow_local_names: bool,
) -> Result<PathBuf, SourceProvenanceError> {
    use SourceProvenanceError::GitFailed;
    if raw.contains(&0)
        || raw.contains(&b'\\')
        || raw.split(|byte| *byte == b'/').any(|segment| {
            matches!(segment, b"" | b"." | b"..") || segment.eq_ignore_ascii_case(b".git")
        })
    {
        return Err(GitFailed);
    }
    if let Ok(text) = std::str::from_utf8(raw)
        && let Ok(path) = RepoPath::new(text)
    {
        return Ok(PathBuf::from(path.as_str()));
    }
    #[cfg(unix)]
    if allow_local_names {
        use std::os::unix::ffi::OsStrExt as _;
        return Ok(PathBuf::from(OsStr::from_bytes(raw)));
    }
    #[cfg(not(unix))]
    let _ = allow_local_names;
    Err(GitFailed)
}

fn development_git(
    git: &Path,
    root: &Path,
    arguments: &[impl AsRef<OsStr>],
    limit: usize,
) -> Result<Vec<u8>, SourceProvenanceError> {
    let mut command = Command::new(git);
    command
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(arguments)
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(root);
    bounded_git_output(&mut command, limit)
}

fn bounded_git_output(
    command: &mut Command,
    limit: usize,
) -> Result<Vec<u8>, SourceProvenanceError> {
    let mut child = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| SourceProvenanceError::GitUnavailable)?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .ok_or(SourceProvenanceError::GitFailed)
        .and_then(|pipe| {
            pipe.take(limit as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| SourceProvenanceError::GitFailed)
        });
    if read.is_err() || bytes.len() > limit {
        let _ = child.kill();
    }
    let exit = child.wait().map_err(|_| SourceProvenanceError::GitFailed)?;
    read?;
    if bytes.len() > limit {
        return Err(SourceProvenanceError::GitOutputLimit);
    }
    if !exit.success() {
        return Err(SourceProvenanceError::GitFailed);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn affected_paths_reject_concealed_index_entries() -> Result<(), Box<dyn Error>> {
        for flag in ["--assume-unchanged", "--skip-worktree"] {
            let repository = repository()?;
            let root = repository.path();
            let executable = Path::new("/usr/bin/git").canonicalize()?;
            let (_, commit) = inspect_development_identity(root, &executable)?;
            assert!(read_development_affected_paths(root, &executable, &commit)?.is_empty());
            git(root, &["update-index", flag, "tracked.txt"])?;
            fs::write(root.join("tracked.txt"), "changed\n")?;
            assert_eq!(
                read_development_affected_paths(root, &executable, &commit),
                Err(SourceProvenanceError::ConcealedIndex)
            );
        }
        Ok(())
    }

    #[test]
    fn affected_paths_include_gitlinks_despite_local_ignore() -> Result<(), Box<dyn Error>> {
        let parent = repository()?;
        let nested = repository()?;
        let root = parent.path();
        add_submodule(root, nested.path(), "sub")?;
        let executable = Path::new("/usr/bin/git").canonicalize()?;
        let (_, baseline) = inspect_development_identity(root, &executable)?;
        git(root, &["config", "--local", "submodule.sub.ignore", "all"])?;

        let checkout = root.join("sub");
        fs::write(checkout.join("tracked.txt"), "changed nested source\n")?;
        git(&checkout, &["add", "tracked.txt"])?;
        git(&checkout, &["commit", "-qm", "update nested input"])?;
        let changes = read_development_affected_changes(root, &executable, &baseline)?;
        assert!(changes.paths().contains("sub"));
        assert_eq!(
            changes.fallback_reasons(),
            &BTreeSet::from([AffectedFallbackReason::UnclassifiedGitChange])
        );
        git(root, &["add", "--force", "sub"])?;
        assert!(read_development_affected_paths(root, &executable, &baseline)?.contains("sub"));
        Ok(())
    }

    #[test]
    fn affected_change_records_keep_old_names_and_report_unclassifiable_paths()
    -> Result<(), Box<dyn Error>> {
        use AffectedFallbackReason as Fallback;
        let changes = classify_development_paths(
            b"D\0shared/kmp/old.kt\0A\0shared/kmp/new.kt\0T\0apps/android/src\0",
            b"shared/kmp/extra.kt\0unportable\tname\0\xff\0",
            |_| true,
        )?;
        assert_eq!(
            changes.paths(),
            &BTreeSet::from([
                "apps/android/src".to_owned(),
                "shared/kmp/extra.kt".to_owned(),
                "shared/kmp/new.kt".to_owned(),
                "shared/kmp/old.kt".to_owned(),
            ])
        );
        assert_eq!(
            changes.fallback_reasons(),
            &BTreeSet::from([
                Fallback::DeletedOrRenamedPath,
                Fallback::UnclassifiedGitChange,
                Fallback::UnrepresentableGitPath,
            ])
        );
        for (tracked, untracked) in [
            (b"D\0".as_slice(), b"".as_slice()),
            (b"M\0filename".as_slice(), b"".as_slice()),
            (b"M\0\0".as_slice(), b"".as_slice()),
            (b"R100\0old\0new\0".as_slice(), b"".as_slice()),
            (b"".as_slice(), b"unframed".as_slice()),
        ] {
            assert!(matches!(
                classify_development_paths(tracked, untracked, |_| true),
                Err(SourceProvenanceError::GitFailed)
            ));
        }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn added_modified_and_untracked_symlinks_are_unclassified() -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::symlink;

        let repository = repository()?;
        let root = repository.path();
        let executable = Path::new("/usr/bin/git").canonicalize()?;
        fs::create_dir(root.join("src"))?;
        symlink("../tracked.txt", root.join("src/modified"))?;
        git(root, &["add", "src/modified"])?;
        git(root, &["commit", "-qm", "track a link under src"])?;
        let (_, baseline) = inspect_development_identity(root, &executable)?;

        let check = |path: &str| -> Result<(), Box<dyn Error>> {
            let changes = read_development_affected_changes(root, &executable, &baseline)?;
            assert_eq!(changes.paths(), &BTreeSet::from([path.to_owned()]));
            assert_eq!(
                changes.fallback_reasons(),
                &BTreeSet::from([AffectedFallbackReason::UnclassifiedGitChange])
            );
            Ok(())
        };
        fs::remove_file(root.join("src/modified"))?;
        symlink("../.gitignore", root.join("src/modified"))?;
        check("src/modified")?;
        fs::remove_file(root.join("src/modified"))?;
        symlink("../tracked.txt", root.join("src/modified"))?;

        symlink("../tracked.txt", root.join("src/untracked"))?;
        check("src/untracked")?;
        fs::remove_file(root.join("src/untracked"))?;

        symlink("../tracked.txt", root.join("src/added"))?;
        git(root, &["add", "src/added"])?;
        check("src/added")?;
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn captured_path_under_symlink_ancestor_cannot_classify_precisely() -> Result<(), Box<dyn Error>>
    {
        let repository = repository()?;
        let root = repository.path();
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("src/leaf"), "ordinary file\n")?;
        std::os::unix::fs::symlink("src", root.join("alias"))?;
        assert!(root.join("alias/leaf").is_file());
        let changes = classify_development_worktree_paths(root, b"M\0alias/leaf\0", b"")?;
        assert_eq!(changes.paths(), &BTreeSet::from(["alias/leaf".to_owned()]));
        assert_eq!(
            changes.fallback_reasons(),
            &BTreeSet::from([AffectedFallbackReason::UnclassifiedGitChange])
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn affected_staging_retains_local_names_but_requires_confined_paths()
    -> Result<(), Box<dyn Error>> {
        for name in [b"src/removed:local.kt".as_slice(), b"src/\xff".as_slice()] {
            assert!(commit_staging_path(name, false).is_err());
            assert_eq!(
                commit_staging_path(name, true)?
                    .as_os_str()
                    .as_encoded_bytes(),
                name
            );
        }
        for name in [
            b"/abs".as_slice(),
            b"src/../elsewhere",
            b"src/./local",
            b"src/\\omitted",
            b"src/.GiT/config",
        ] {
            assert!(commit_staging_path(name, true).is_err());
        }
        Ok(())
    }

    #[test]
    fn commit_archive_is_bounded_by_entry_count_and_bytes() -> Result<(), Box<dyn Error>> {
        let repository = repository()?;
        let root = repository.path();
        let executable = Path::new("/usr/bin/git").canonicalize()?;
        let (_, commit) = inspect_development_identity(root, &executable)?;
        assert!(matches!(
            read_development_commit_archive(root, &executable, &commit, 1, 65_536, false),
            Err(SourceProvenanceError::GitOutputLimit)
        ));
        assert!(matches!(
            read_development_commit_archive(root, &executable, &commit, 2, 512, false),
            Err(SourceProvenanceError::GitOutputLimit)
        ));
        let (bytes, _) =
            read_development_commit_archive(root, &executable, &commit, 2, 65_536, false)?;
        assert!(bytes.len() > 512);
        Ok(())
    }

    #[test]
    fn commit_tree_verifies_extracted_paths_and_bytes() -> Result<(), Box<dyn Error>> {
        let repository = repository()?;
        let root = repository.path();
        let executable = Path::new("/usr/bin/git").canonicalize()?;
        let (_, commit) = inspect_development_identity(root, &executable)?;
        let (_, tree) =
            read_development_commit_archive(root, &executable, &commit, 2, 65_536, false)?;
        let staging = tempfile::tempdir()?;
        let destination = staging.path();
        fs::copy(root.join(".gitignore"), destination.join(".gitignore"))?;
        assert_eq!(
            tree.verify_staging(root, &executable, destination),
            Err(SourceProvenanceError::GitArchiveMismatch)
        );
        fs::copy(root.join("tracked.txt"), destination.join("tracked.txt"))?;
        tree.verify_staging(root, &executable, destination)?;
        fs::write(destination.join("tracked.txt"), "transformed\n")?;
        assert_eq!(
            tree.verify_staging(root, &executable, destination),
            Err(SourceProvenanceError::GitArchiveMismatch)
        );
        Ok(())
    }

    #[test]
    fn development_observations_preserve_dirty_status_and_reject_a_changed_checkout()
    -> Result<(), Box<dyn Error>> {
        let source = DevelopmentSource {
            repository: "https://example.com/fixture/worker".parse()?,
            source_commit: "0123456789012345678901234567890123456789".parse()?,
            untracked_inputs: false,
        };
        let mut dirty = source.clone();
        dirty.untracked_inputs = true;
        assert!(source.clone().confirm(&dirty)?.untracked_inputs());
        assert!(dirty.clone().confirm(&source)?.untracked_inputs());
        dirty.source_commit = "abcdefabcdefabcdefabcdefabcdefabcdefabcd".parse()?;
        assert_eq!(
            source.confirm(&dirty),
            Err(SourceProvenanceError::ExecutionSourceChanged)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn source_identity_reads_reject_oversized_remote() -> Result<(), Box<dyn Error>> {
        let repository = repository()?;
        let root = repository.path();
        let remote = format!("https://example.com/{}", "a".repeat(9 * 1024));
        git(root, &["config", "remote.origin.url", &remote])?;
        let executable = Path::new("/usr/bin/git").canonicalize()?;
        assert_eq!(
            inspect_development_identity(root, &executable),
            Err(SourceProvenanceError::GitOutputLimit)
        );
        assert_eq!(
            inspect_source_provenance(root),
            Err(SourceProvenanceError::GitOutputLimit)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn development_git_does_not_run_the_repository_monitor() -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let repository = repository()?;
        let root = repository.path();
        let monitor = root.join(".git/monitor-fixture");
        fs::write(&monitor, b"#!/bin/sh\n/usr/bin/touch monitor-ran\nexit 0\n")?;
        fs::set_permissions(&monitor, fs::Permissions::from_mode(0o700))?;
        git(
            root,
            &[
                "config",
                "core.fsmonitor",
                monitor.to_str().ok_or("monitor path")?,
            ],
        )?;
        let executable = Path::new("/usr/bin/git").canonicalize()?;
        let original = inspect_development_source(root, &executable)?;
        assert!(!original.untracked_inputs());
        fs::write(root.join("untracked.txt"), "fixture\n")?;
        let next = inspect_development_source(root, &executable)?;
        assert!(original.confirm(&next)?.untracked_inputs());
        assert!(!root.join("monitor-ran").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn development_git_rejects_missing_promised_head_without_transport()
    -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let repository = repository()?;
        let root = repository.path().canonicalize()?;
        let transport = root.join(".git/transport-fixture");
        fs::write(
            &transport,
            b"#!/bin/sh\n/usr/bin/touch \"$0.ran\"\nexit 1\n",
        )?;
        fs::set_permissions(&transport, fs::Permissions::from_mode(0o700))?;
        git(&root, &["config", "core.repositoryformatversion", "1"])?;
        git(&root, &["config", "extensions.partialClone", "origin"])?;
        git(&root, &["config", "remote.origin.promisor", "true"])?;
        git(
            &root,
            &[
                "config",
                "remote.origin.url",
                "https://example.invalid/worker",
            ],
        )?;
        git(&root, &["config", "protocol.ext.allow", "always"])?;
        let rewrite = format!("url.ext::{}.insteadOf", transport.display());
        git(
            &root,
            &["config", &rewrite, "https://example.invalid/worker"],
        )?;
        git(
            &root,
            &["symbolic-ref", "HEAD", "refs/heads/missing-fixture"],
        )?;
        fs::write(
            root.join(".git/refs/heads/missing-fixture"),
            b"0123456789012345678901234567890123456789\n",
        )?;
        let executable = Path::new("/usr/bin/git").canonicalize()?;
        assert_eq!(
            inspect_development_source(&root, &executable),
            Err(SourceProvenanceError::GitFailed)
        );
        assert!(!root.join(".git/transport-fixture.ran").exists());
        Ok(())
    }

    fn git(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
        let status = Command::new("git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(arguments)
            .current_dir(root)
            .status()?;
        if !status.success() {
            return Err("git fixture command failed".into());
        }
        Ok(())
    }

    fn repository() -> Result<tempfile::TempDir, Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        git(root, &["init", "-q"])?;
        git(
            root,
            &[
                "remote",
                "add",
                "origin",
                "git@github.com:example/project.git",
            ],
        )?;
        fs::write(root.join(".gitignore"), ".eqm/\ngenerated/\n")?;
        fs::write(root.join("tracked.txt"), "one\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "fixture"])?;
        Ok(directory)
    }

    /// Adds and commits one local submodule. Setup failure is returned, never
    /// silently treated as a passed regression.
    fn add_submodule(parent: &Path, source: &Path, name: &str) -> Result<(), Box<dyn Error>> {
        let source = source.to_str().ok_or("submodule source path")?;
        let status = Command::new("git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source,
                name,
            ])
            .current_dir(parent)
            .status()?;
        if !status.success() {
            return Err(format!("submodule add {name} failed").into());
        }
        git(parent, &["commit", "-qm", &format!("add submodule {name}")])?;
        Ok(())
    }

    fn update_submodules_recursive(root: &Path) -> Result<(), Box<dyn Error>> {
        let status = Command::new("git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "--init",
                "--recursive",
            ])
            .current_dir(root)
            .status()?;
        if !status.success() {
            return Err("recursive submodule update failed".into());
        }
        Ok(())
    }

    #[test]
    fn supported_remote_encodings_map_to_one_identity() -> Result<(), Box<dyn Error>> {
        let expected = "https://github.com/example/project";
        for remote in [
            "git@github.com:example/project.git",
            "git@github.com:example/project",
            "ssh://git@github.com/example/project.git",
            "ssh://github.com/example/project",
            "https://github.com/example/project",
            "https://github.com/example/project.git",
            "https://github.com/example/project/",
        ] {
            assert_eq!(
                normalize_repository_identity(remote)?.as_str(),
                expected,
                "remote {remote} must normalize deliberately"
            );
        }
        Ok(())
    }

    #[test]
    fn unsupported_or_missing_remotes_are_errors() {
        assert_eq!(
            normalize_repository_identity(""),
            Err(SourceProvenanceError::MissingRemote)
        );
        assert_eq!(
            normalize_repository_identity("git://github.com/example/project.git"),
            Err(SourceProvenanceError::UnsupportedRemote)
        );
        assert_eq!(
            normalize_repository_identity("git@github.com"),
            Err(SourceProvenanceError::UnsupportedRemote)
        );
        assert!(matches!(
            normalize_repository_identity("https://github.com/example/project name"),
            Err(SourceProvenanceError::Identity(_))
        ));
    }

    #[test]
    fn clean_tree_is_clean_and_modified_or_untracked_content_is_dirty() -> Result<(), Box<dyn Error>>
    {
        let directory = repository()?;
        let root = directory.path();
        let clean = inspect_source_provenance(root)?;
        assert!(clean.clean());
        assert!(!clean.dirty());
        assert_eq!(
            clean.repository().as_str(),
            "https://github.com/example/project"
        );

        fs::write(root.join("tracked.txt"), "two\n")?;
        assert!(inspect_source_provenance(root)?.dirty());

        git(root, &["checkout", "--", "tracked.txt"])?;
        assert!(inspect_source_provenance(root)?.clean());

        fs::write(root.join("untracked.txt"), "new\n")?;
        assert!(inspect_source_provenance(root)?.dirty());
        Ok(())
    }

    #[test]
    fn missing_repository_is_reported() {
        let root = PathBuf::from("/definitely-not-a-git-repository");
        assert!(matches!(
            inspect_source_provenance(&root),
            Err(SourceProvenanceError::GitUnavailable | SourceProvenanceError::GitFailed)
        ));
    }

    #[test]
    fn reserved_output_tree_is_neutral_but_other_ignored_content_is_not()
    -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        // Untracked generated output under `.eqm/` is neutral.
        fs::create_dir_all(root.join(".eqm/results"))?;
        fs::write(root.join(".eqm/results/one.json"), "{}")?;
        assert!(inspect_source_provenance(root)?.clean());
        // A path with a newline under the reserved tree is still neutral, which
        // proves the NUL-delimited parser does not mis-split.
        fs::write(root.join(".eqm/odd\nname.json"), "{}")?;
        assert!(inspect_source_provenance(root)?.clean());
        // A near-miss prefix is not the reserved tree.
        fs::write(root.join(".eqm-other.txt"), "x")?;
        assert!(inspect_source_provenance(root)?.dirty());
        fs::remove_file(root.join(".eqm-other.txt"))?;
        // Ignored content outside the reserved tree is conservative dirty.
        fs::create_dir_all(root.join("generated"))?;
        fs::write(root.join("generated/source.txt"), "x")?;
        assert!(inspect_source_provenance(root)?.dirty());
        Ok(())
    }

    #[test]
    fn tracked_staged_deleted_and_untracked_changes_are_dirty() -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        // Tracked worktree modification.
        fs::write(root.join("tracked.txt"), "two\n")?;
        assert!(inspect_source_provenance(root)?.dirty());
        // Staged change.
        git(root, &["add", "tracked.txt"])?;
        assert!(inspect_source_provenance(root)?.dirty());
        git(root, &["reset", "-q", "--hard", "HEAD"])?;
        assert!(inspect_source_provenance(root)?.clean());
        // Deletion.
        fs::remove_file(root.join("tracked.txt"))?;
        assert!(inspect_source_provenance(root)?.dirty());
        git(root, &["checkout", "--", "tracked.txt"])?;
        // Non-output untracked file.
        fs::write(root.join("untracked.txt"), "new\n")?;
        assert!(inspect_source_provenance(root)?.dirty());
        Ok(())
    }

    #[test]
    fn tracked_change_inside_reserved_output_tree_is_dirty() -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        fs::create_dir_all(root.join(".eqm"))?;
        fs::write(root.join(".eqm/tracked.json"), "one")?;
        git(root, &["add", "-f", ".eqm/tracked.json"])?;
        git(root, &["commit", "-qm", "tracked output"])?;
        assert!(inspect_source_provenance(root)?.clean());
        fs::write(root.join(".eqm/tracked.json"), "two")?;
        assert!(inspect_source_provenance(root)?.dirty());
        Ok(())
    }

    #[test]
    fn populated_nested_repository_is_inspected_and_clean() -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        let child = repository()?;
        add_submodule(root, child.path(), "sub")?;
        assert!(inspect_source_provenance(root)?.clean());
        Ok(())
    }

    #[test]
    fn nested_ingress_handles_spaces_and_newlines_in_gitlink_paths() -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        // A spaced submodule name registers through the ordinary path.
        let spaced = repository()?;
        add_submodule(root, spaced.path(), "sub module")?;
        assert!(inspect_source_provenance(root)?.clean());
        // Git rejects a newline in a `.gitmodules` key, so the newline path is a
        // populated nested repository bound by a direct index Gitlink entry.
        let newline_name = "sub\nmodule";
        let newline_root = root.join(newline_name);
        fs::create_dir_all(&newline_root)?;
        git(&newline_root, &["init", "-q"])?;
        fs::write(newline_root.join("inner.txt"), "one\n")?;
        git(&newline_root, &["add", "."])?;
        git(&newline_root, &["commit", "-qm", "inner"])?;
        let head = git_stdout(&newline_root, &["rev-parse", "HEAD"])?;
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},{newline_name}"),
            ],
        )?;
        git(root, &["commit", "-qm", "bind newline gitlink"])?;
        assert!(
            inspect_source_provenance(root)?.clean(),
            "a populated nested repository with a newline in its path must inspect"
        );
        // A nested modification is still observed through the odd path name.
        fs::write(root.join("sub\nmodule/untracked.txt"), "x\n")?;
        assert!(inspect_source_provenance(root)?.dirty());
        fs::remove_file(root.join("sub\nmodule/untracked.txt"))?;
        assert!(inspect_source_provenance(root)?.clean());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn intermediate_symlink_escape_is_rejected_before_child_git() -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        // An external directory containing a populated nested repository.
        let external = tempfile::tempdir()?;
        let inner = external.path().join("sub");
        fs::create_dir_all(&inner)?;
        git(&inner, &["init", "-q"])?;
        fs::write(inner.join("inner.txt"), "one\n")?;
        git(&inner, &["add", "."])?;
        git(&inner, &["commit", "-qm", "inner"])?;
        let head = git_stdout(&inner, &["rev-parse", "HEAD"])?;
        // The declared Gitlink path descends through a symlinked ancestor; the
        // external child has a matching HEAD, so the only reason to reject is
        // the confinement check, not a Gitlink mismatch.
        std::os::unix::fs::symlink(external.path(), root.join("escape"))?;
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},escape/sub"),
            ],
        )?;
        assert_eq!(
            inspect_source_provenance(root),
            Err(SourceProvenanceError::NestedUnavailable)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn final_symlink_escape_is_rejected_before_child_git() -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        let external = repository()?;
        let head = git_stdout(external.path(), &["rev-parse", "HEAD"])?;
        std::os::unix::fs::symlink(external.path(), root.join("link"))?;
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},link"),
            ],
        )?;
        assert_eq!(
            inspect_source_provenance(root),
            Err(SourceProvenanceError::NestedUnavailable)
        );
        Ok(())
    }

    #[test]
    fn concealed_nested_modification_is_rejected_for_each_flag() -> Result<(), Box<dyn Error>> {
        for flag in ["--skip-worktree", "--assume-unchanged"] {
            let directory = repository()?;
            let root = directory.path();
            let child = repository()?;
            add_submodule(root, child.path(), "sub")?;
            let child_root = root.join("sub");
            fs::write(child_root.join("tracked.txt"), "two\n")?;
            git(&child_root, &["update-index", flag, "tracked.txt"])?;
            assert_eq!(
                inspect_source_provenance(root),
                Err(SourceProvenanceError::NestedConcealed),
                "{flag} must not conceal nested source"
            );
        }
        Ok(())
    }

    #[test]
    fn nested_untracked_ignored_and_output_content_is_not_neutral() -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        let child = repository()?;
        add_submodule(root, child.path(), "sub")?;
        assert!(inspect_source_provenance(root)?.clean());
        // Untracked nested source.
        fs::write(root.join("sub/untracked.txt"), "x\n")?;
        assert!(inspect_source_provenance(root)?.dirty());
        fs::remove_file(root.join("sub/untracked.txt"))?;
        // Ignored nested source is not concealed.
        fs::create_dir_all(root.join("sub/generated"))?;
        fs::write(root.join("sub/generated/source.txt"), "x\n")?;
        assert!(inspect_source_provenance(root)?.dirty());
        // The nested `.eqm/` tree is not the owning root's reserved output.
        fs::create_dir_all(root.join("sub/.eqm"))?;
        fs::write(root.join("sub/.eqm/one.json"), "{}")?;
        assert!(inspect_source_provenance(root)?.dirty());
        Ok(())
    }

    #[test]
    fn nested_head_mismatch_is_rejected() -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        let child = repository()?;
        fs::write(child.path().join("tracked.txt"), "two\n")?;
        git(child.path(), &["commit", "-qam", "second"])?;
        add_submodule(root, child.path(), "sub")?;
        // Move the populated child off its declared Gitlink commit.
        git(&root.join("sub"), &["checkout", "-q", "HEAD~1"])?;
        assert_eq!(
            inspect_source_provenance(root),
            Err(SourceProvenanceError::NestedHeadMismatch)
        );
        Ok(())
    }

    #[test]
    fn uninitialized_nested_gitlink_is_unavailable() -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        let head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(root)
            .output()?;
        let head = String::from_utf8(head.stdout)?.trim().to_owned();
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},sub"),
            ],
        )?;
        git(root, &["commit", "-qm", "add uninitialized gitlink"])?;
        assert_eq!(
            inspect_source_provenance(root),
            Err(SourceProvenanceError::NestedUnavailable)
        );
        Ok(())
    }

    #[test]
    fn nested_depth_is_traversed_and_concealed_grandchild_is_rejected() -> Result<(), Box<dyn Error>>
    {
        let directory = repository()?;
        let root = directory.path();
        let child = repository()?;
        let grandchild = repository()?;
        add_submodule(child.path(), grandchild.path(), "inner")?;
        add_submodule(root, child.path(), "sub")?;
        update_submodules_recursive(root)?;
        assert!(inspect_source_provenance(root)?.clean());
        let inner = root.join("sub/inner");
        fs::write(inner.join("tracked.txt"), "two\n")?;
        git(&inner, &["update-index", "--skip-worktree", "tracked.txt"])?;
        assert_eq!(
            inspect_source_provenance(root),
            Err(SourceProvenanceError::NestedConcealed)
        );
        Ok(())
    }

    #[test]
    fn nested_traversal_bounds_are_typed_unavailable() -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        let mut counted = InspectionState {
            repositories: MAX_NESTED_REPOSITORIES,
            ..InspectionState::default()
        };
        assert_eq!(
            inspect_repository(root, true, 0, &mut counted),
            Err(SourceProvenanceError::NestedLimit)
        );
        let mut revisited = InspectionState {
            visited: BTreeSet::from([root.canonicalize()?]),
            ..InspectionState::default()
        };
        assert_eq!(
            inspect_repository(root, true, 0, &mut revisited),
            Err(SourceProvenanceError::NestedLimit)
        );
        Ok(())
    }

    #[test]
    fn root_clean_dirty_and_unconfigured_controls_are_preserved() -> Result<(), Box<dyn Error>> {
        let directory = repository()?;
        let root = directory.path();
        assert!(inspect_source_provenance(root)?.clean());
        fs::write(root.join("tracked.txt"), "two\n")?;
        assert!(inspect_source_provenance(root)?.dirty());
        let no_remote = tempfile::tempdir()?;
        git(no_remote.path(), &["init", "-q"])?;
        assert_eq!(
            inspect_source_provenance(no_remote.path()),
            Err(SourceProvenanceError::GitFailed)
        );
        Ok(())
    }
}
