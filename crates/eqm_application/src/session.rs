//! Prepared workspace session ownership.
//!
//! Loading, resolving, expanding, and canonicalizing a workspace happens here,
//! once, for every transport. A [`PreparedSession`] is immutable and borrowable:
//! adapters read the same finalized graph and source map without reloading the
//! workspace or re-deriving conformance.

use crate::clock::ClockError;
use crate::cohort::{CohortError, resolve_cohort};
use eqm_domain::{DigestDomain, RepoPath, RepoPathError, SchemaVersion, Sha256Digest, UtcInstant};
use eqm_engine::{
    FinalizedWorkspaceGraph, FragmentDigestMap, ResolutionError, expand_fragments, resolve_graph,
};
use eqm_manifest::{
    CanonicalizationError, LoadError, approval_graph_digest_v1, canonicalize_fragment,
    canonicalize_graph, canonicalize_graph_v2, load_workspace,
};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::path::{Path, PathBuf};

/// Immutable inputs used to prepare one workspace session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionRequest {
    config: Option<RepoPath>,
    evaluation_time: UtcInstant,
}

impl SessionRequest {
    /// Captures loading inputs and one explicit evaluation instant.
    #[must_use]
    pub const fn new(config: Option<RepoPath>, evaluation_time: UtcInstant) -> Self {
        Self {
            config,
            evaluation_time,
        }
    }

    /// Returns the explicit configuration path, if any.
    #[must_use]
    pub const fn config(&self) -> Option<&RepoPath> {
        self.config.as_ref()
    }

    /// Returns the explicit evaluation instant for this request.
    #[must_use]
    pub const fn evaluation_time(&self) -> UtcInstant {
        self.evaluation_time
    }
}

/// One fully loaded, resolved, invariant-checked, expanded, canonical session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedSession {
    repository_root: PathBuf,
    finalized: FinalizedWorkspaceGraph,
    source_map: BTreeMap<Box<str>, RepoPath>,
    workspace_digest: Sha256Digest,
    graph_version: SchemaVersion,
    evaluation_time: UtcInstant,
}

impl PreparedSession {
    /// Returns the canonical repository root used for confined inspection.
    #[must_use]
    pub fn repository_root(&self) -> &Path {
        &self.repository_root
    }

    /// Returns the finalized graph used by every query in the session.
    #[must_use]
    pub const fn finalized(&self) -> &FinalizedWorkspaceGraph {
        &self.finalized
    }

    /// Returns semantic authority keys mapped to repository-relative sources.
    #[must_use]
    pub const fn source_map(&self) -> &BTreeMap<Box<str>, RepoPath> {
        &self.source_map
    }

    /// Returns the exact canonical semantic workspace digest.
    #[must_use]
    pub const fn workspace_digest(&self) -> Sha256Digest {
        self.workspace_digest
    }

    /// Returns the finalized workspace identity with exact integer precision.
    /// The v2 workspace digest already uses lossless wire integers.
    pub fn approval_workspace_digest(&self) -> Result<Sha256Digest, SessionError> {
        match self.graph_version {
            SchemaVersion::V1 => {
                approval_graph_digest_v1(self.finalized.graph()).map_err(SessionError::Canonicalize)
            }
            SchemaVersion::V2 => Ok(self.workspace_digest),
        }
    }

    /// Returns the exact authored workspace version that selected the graph
    /// representation. This is `V1` only for a genuine v1 projection; a v2
    /// workspace is never silently labelled as v1.
    #[must_use]
    pub const fn semantic_graph_version(&self) -> SchemaVersion {
        self.graph_version
    }

    /// Returns the domain label under which [`Self::workspace_digest`] was
    /// produced, so an aggregate SHA cannot be mistaken for a v1 identity.
    #[must_use]
    pub const fn semantic_graph_domain(&self) -> DigestDomain {
        match self.graph_version {
            SchemaVersion::V1 => DigestDomain::SemanticGraph,
            SchemaVersion::V2 => DigestDomain::SemanticGraphV2,
        }
    }

    /// Returns the explicit evaluation instant captured for this session.
    #[must_use]
    pub const fn evaluation_time(&self) -> UtcInstant {
        self.evaluation_time
    }
}

/// Stable prepared-session stage failure retaining its causal error.
#[derive(Debug)]
pub enum SessionError {
    /// The host evaluation instant was unavailable.
    Clock(ClockError),
    /// The explicit configuration path was not repository-relative.
    ConfigPath(RepoPathError),
    /// The workspace could not be loaded.
    Load(LoadError),
    /// References could not be resolved.
    Resolve(ResolutionError),
    /// A fragment could not be canonicalized.
    FragmentDigest(CanonicalizationError),
    /// Fragments could not be expanded.
    Expand(ResolutionError),
    /// The expanded graph could not be canonicalized.
    Canonicalize(CanonicalizationError),
    /// A loaded compatibility cohort failed graph-owned validation.
    Cohort(CohortError),
}

impl Display for SessionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Clock(error) => write!(formatter, "session evaluation time failed: {error}"),
            Self::ConfigPath(error) => {
                write!(formatter, "session configuration path is invalid: {error}")
            }
            Self::Load(error) => write!(formatter, "session workspace load failed: {error}"),
            Self::Resolve(error) => write!(formatter, "session graph resolution failed: {error}"),
            Self::FragmentDigest(error) => {
                write!(formatter, "session fragment digest failed: {error}")
            }
            Self::Expand(error) => write!(formatter, "session fragment expansion failed: {error}"),
            Self::Canonicalize(error) => {
                write!(formatter, "session canonicalization failed: {error}")
            }
            Self::Cohort(error) => {
                write!(formatter, "session cohort validation failed: {error}")
            }
        }
    }
}

impl Error for SessionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Clock(error) => Some(error),
            Self::ConfigPath(error) => Some(error),
            Self::Load(error) => Some(error),
            Self::Resolve(error) | Self::Expand(error) => Some(error),
            Self::FragmentDigest(error) | Self::Canonicalize(error) => Some(error),
            Self::Cohort(error) => Some(error),
        }
    }
}

/// Prepares one immutable session without execution or workspace writes.
pub fn prepare(request: &SessionRequest, start: &Path) -> Result<PreparedSession, SessionError> {
    let loaded = load_workspace(start, request.config()).map_err(SessionError::Load)?;
    let repository_root = loaded.repository_root().to_path_buf();
    let source_map = loaded.source_map().clone();
    let graph = resolve_graph(loaded.graph_input().clone(), loaded.source_map())
        .map_err(SessionError::Resolve)?;
    let digests: FragmentDigestMap = graph
        .fragments()
        .iter()
        .map(|(key, fragment)| {
            canonicalize_fragment(fragment)
                .map(|value| (key.clone(), value.digest()))
                .map_err(SessionError::FragmentDigest)
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let finalized =
        expand_fragments(graph, &digests, loaded.source_map()).map_err(SessionError::Expand)?;
    // Validate every loaded cohort before a prepared session can succeed. Each
    // cohort must be the exact graph-owned record, resolve exactly one scenario
    // revision, cover all and only the scenario occurrences with complete
    // content axes, and carry the independently projected graph configuration.
    for cohort in finalized.graph().cohorts().values() {
        resolve_cohort(&finalized, cohort).map_err(SessionError::Cohort)?;
    }
    // Choose the graph representation from the exact authored workspace
    // version. A v2 workspace is never projected as v1 and a v1 graph carrying
    // v2-only metadata is rejected by `canonicalize_graph` rather than lossily
    // omitted.
    let graph_version = loaded.authored_version();
    let workspace_digest = match graph_version {
        SchemaVersion::V1 => canonicalize_graph(finalized.graph())
            .map_err(SessionError::Canonicalize)?
            .digest(),
        SchemaVersion::V2 => canonicalize_graph_v2(finalized.graph())
            .map_err(SessionError::Canonicalize)?
            .digest()
            .as_digest(),
    };
    Ok(PreparedSession {
        repository_root,
        finalized,
        source_map,
        workspace_digest,
        graph_version,
        evaluation_time: request.evaluation_time(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    use std::fs;

    fn example() -> Result<tempfile::TempDir, Box<dyn Error>> {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/android-ios");
        let repository = tempfile::tempdir()?;
        copy_directory(&source, repository.path())?;
        fs::create_dir(repository.path().join(".git"))?;
        Ok(repository)
    }

    fn copy_directory(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let target = destination.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_directory(&entry.path(), &target)?;
            } else {
                fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }

    #[test]
    fn unavailable_start_retains_the_config_cause() -> Result<(), Box<dyn Error>> {
        let missing = Path::new("/definitely-not-an-eqm-workspace");
        let request = SessionRequest::new(None, "2026-01-02T03:04:05Z".parse()?);
        match prepare(&request, missing) {
            Err(SessionError::Load(LoadError::Config(error))) => {
                assert_eq!(error, eqm_manifest::ConfigError::StartUnavailable);
            }
            other => return Err(format!("expected a config cause, got {other:?}").into()),
        }
        Ok(())
    }

    #[test]
    fn load_error_causes_survive_standard_error_chaining() -> Result<(), Box<dyn Error>> {
        let missing = Path::new("/definitely-not-an-eqm-workspace");
        let request = SessionRequest::new(None, "2026-01-02T03:04:05Z".parse()?);
        let error = match prepare(&request, missing) {
            Err(error) => error,
            Ok(_) => return Err("expected preparation to fail".into()),
        };
        let load = error.source().ok_or("session error lost its cause")?;
        let config = load.source().ok_or("load error lost its cause")?;
        assert_eq!(
            config.downcast_ref::<eqm_manifest::ConfigError>(),
            Some(&eqm_manifest::ConfigError::StartUnavailable)
        );
        Ok(())
    }

    #[test]
    fn malformed_graph_retains_the_resolution_cause() -> Result<(), Box<dyn Error>> {
        let repository = example()?;
        let journey = repository.path().join("eqm/contracts/auth.signup.toml");
        let text = fs::read_to_string(&journey)?.replace(
            "capability = \"account.create\"",
            "capability = \"account.missing\"",
        );
        fs::write(&journey, text)?;
        let request = SessionRequest::new(None, "2026-01-02T03:04:05Z".parse()?);
        match prepare(&request, repository.path()) {
            Err(SessionError::Resolve(ResolutionError::Findings(findings))) => {
                assert!(!findings.is_empty());
            }
            other => return Err(format!("expected a resolution cause, got {other:?}").into()),
        }
        Ok(())
    }

    #[test]
    fn injected_evaluation_time_is_repeatable_and_does_not_move_identity()
    -> Result<(), Box<dyn Error>> {
        let repository = example()?;
        let first_at: UtcInstant = "2026-01-02T03:04:05Z".parse()?;
        let later_at: UtcInstant = "2026-02-03T04:05:06Z".parse()?;
        let first = prepare(&SessionRequest::new(None, first_at), repository.path())?;
        let repeat = prepare(&SessionRequest::new(None, first_at), repository.path())?;
        let moved = prepare(&SessionRequest::new(None, later_at), repository.path())?;
        assert_eq!(first, repeat);
        assert_eq!(first.evaluation_time(), first_at);
        assert_eq!(moved.evaluation_time(), later_at);
        assert_eq!(first.workspace_digest(), moved.workspace_digest());
        assert_eq!(first.finalized(), moved.finalized());
        Ok(())
    }
}
