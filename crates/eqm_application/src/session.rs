//! Prepared workspace session ownership.
//!
//! Loading, resolving, expanding, and canonicalizing a workspace happens here,
//! once, for every transport. A [`PreparedSession`] is immutable and borrowable:
//! adapters read the same finalized graph and source map without reloading the
//! workspace or re-deriving conformance.

use crate::clock::ClockError;
use crate::cohort::{CohortError, resolve_cohort};
use crate::preparation_cache::{PreparationCache, retention_weight};
use eqm_domain::{
    DigestDomain, RepoPath, RepoPathError, RiskClass, SchemaVersion, Sha256Digest, UtcInstant,
    WorkspaceGraph,
};
use eqm_engine::{
    FinalizedWorkspaceGraph, FragmentDigestMap, MAX_COMPLETE_COVERAGE_WORK, ResolutionError,
    expand_fragments, resolve_graph,
};
use eqm_manifest::{
    CanonicalizationError, LoadError, WorkspaceLoadLimits, approval_graph_digest_v1,
    canonicalize_fragment, canonicalize_graph, canonicalize_graph_v2,
    load_workspace_with_source_identity,
};
use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

mod generated;
pub use generated::{DevelopmentStateInspection, inspect_development_state};

/// Immutable inputs used to prepare one workspace session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionRequest {
    config: Option<RepoPath>,
    evaluation_time: UtcInstant,
    limits: Option<PreparationLimits>,
}

/// Trusted ceilings for workspace discovery and preparation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreparationLimits {
    /// Bounded workspace input reads and traversals.
    pub workspace: WorkspaceLoadLimits,
    /// Cumulative requirement and pin work before materializing expansion.
    pub expansion_work: usize,
    /// Cumulative canonical bytes contributed by referenced fragment copies.
    pub fragment_bytes: usize,
    /// Maximum declared combination count for one profile or policy.
    pub profile_combinations: usize,
}

impl Default for PreparationLimits {
    fn default() -> Self {
        Self {
            workspace: WorkspaceLoadLimits::default(),
            expansion_work: MAX_COMPLETE_COVERAGE_WORK,
            fragment_bytes: eqm_manifest::confined::MAX_INGRESS_BATCH_BYTES,
            profile_combinations: MAX_COMPLETE_COVERAGE_WORK,
        }
    }
}

impl SessionRequest {
    /// Captures loading inputs and one explicit evaluation instant.
    #[must_use]
    pub const fn new(config: Option<RepoPath>, evaluation_time: UtcInstant) -> Self {
        Self {
            config,
            evaluation_time,
            limits: None,
        }
    }

    /// Applies independently configured preparation limits to this request.
    #[must_use]
    pub const fn with_limits(mut self, limits: PreparationLimits) -> Self {
        self.limits = Some(limits);
        self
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

    /// Finds an existing development evidence store for inspection.
    /// A workspace can be prepared successfully with no generated evidence.
    pub fn evidence_store(
        &self,
    ) -> Result<Option<crate::storage::ReadOnlyStore>, crate::storage::StoreRootError> {
        crate::storage::open_read_only_store(crate::storage::StoreLocation::Development {
            repository: self.repository_root(),
        })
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
    /// Expanding the complete graph would exceed the configured work budget.
    ExpansionBudget,
    /// Repeated fragment references exceed the configured byte budget.
    FragmentByteBudget,
    /// A declared profile space exceeds the configured combination budget.
    ProfileBudget,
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
            Self::ExpansionBudget => {
                formatter.write_str("workspace exceeds its fragment expansion work budget")
            }
            Self::FragmentByteBudget => {
                formatter.write_str("workspace exceeds its expanded fragment byte budget")
            }
            Self::ProfileBudget => {
                formatter.write_str("workspace exceeds its profile combination budget")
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
            Self::ExpansionBudget | Self::FragmentByteBudget | Self::ProfileBudget => None,
        }
    }
}

/// Prepares one immutable session without execution or workspace writes.
pub fn prepare(request: &SessionRequest, start: &Path) -> Result<PreparedSession, SessionError> {
    prepare_with_caches(request, start, &WORKSPACE_PROJECTIONS, &PREPARED_GRAPHS)
}

const MAX_RETAINED_PROJECTIONS: usize = 64;
type ProjectionKey = (SchemaVersion, Sha256Digest);
type ProjectionCache = Mutex<VecDeque<(ProjectionKey, Sha256Digest)>>;
static WORKSPACE_PROJECTIONS: ProjectionCache = Mutex::new(VecDeque::new());
type GraphCache = Mutex<PreparationCache<PreparedGraph>>;
static PREPARED_GRAPHS: GraphCache = Mutex::new(PreparationCache::new());

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct GraphKey {
    source: ProjectionKey,
    limits: PreparationLimits,
}

#[derive(Debug)]
struct PreparedGraph {
    key: GraphKey,
    finalized: FinalizedWorkspaceGraph,
    workspace_digest: Sha256Digest,
}

#[cfg(test)]
fn prepare_with_projection_cache(
    request: &SessionRequest,
    start: &Path,
    projections: &ProjectionCache,
) -> Result<PreparedSession, SessionError> {
    prepare_with_caches(
        request,
        start,
        projections,
        &Mutex::new(PreparationCache::new()),
    )
}

fn prepare_with_caches(
    request: &SessionRequest,
    start: &Path,
    projections: &ProjectionCache,
    graphs: &GraphCache,
) -> Result<PreparedSession, SessionError> {
    let limits = request.limits.unwrap_or_default();
    let (loaded, source_identity) =
        load_workspace_with_source_identity(start, request.config(), limits.workspace)
            .map_err(SessionError::Load)?;
    let repository_root = loaded.repository_root().to_path_buf();
    let source_map = loaded.source_map().clone();
    let graph_version = loaded.authored_version();
    let key = GraphKey {
        source: (graph_version, source_identity),
        limits,
    };
    let cached = graphs
        .lock()
        .ok()
        .and_then(|cache| cache.get(|entry| entry.key == key));
    let (finalized, workspace_digest) = if let Some(entry) = cached {
        (entry.finalized.clone(), entry.workspace_digest)
    } else {
        let entry = Arc::new(prepare_graph(loaded, &source_map, key, projections)?);
        if let Some(weight) = retention_weight(entry.as_ref())
            && let Ok(mut cache) = graphs.lock()
            && cache.get(|entry| entry.key == key).is_none()
        {
            cache.insert(weight, Arc::clone(&entry));
        }
        match Arc::try_unwrap(entry) {
            Ok(entry) => (entry.finalized, entry.workspace_digest),
            Err(entry) => (entry.finalized.clone(), entry.workspace_digest),
        }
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

fn prepare_graph(
    loaded: eqm_manifest::LoadedWorkspace,
    source_map: &BTreeMap<Box<str>, RepoPath>,
    key: GraphKey,
    projections: &ProjectionCache,
) -> Result<PreparedGraph, SessionError> {
    let graph =
        resolve_graph(loaded.into_graph_input(), source_map).map_err(SessionError::Resolve)?;
    let digests = prepare_expansion(&graph, key.limits)?;
    check_profile_budget(&graph, key.limits.profile_combinations)?;
    let finalized = expand_fragments(graph, &digests, source_map).map_err(SessionError::Expand)?;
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
    let workspace_digest =
        project_workspace_digest(finalized.graph(), key.source.0, key.source.1, projections)?;
    Ok(PreparedGraph {
        key,
        finalized,
        workspace_digest,
    })
}

fn project_workspace_digest(
    graph: &WorkspaceGraph,
    schema: SchemaVersion,
    source_identity: Sha256Digest,
    cache: &ProjectionCache,
) -> Result<Sha256Digest, SessionError> {
    cached_projection(cache, (schema, source_identity), || {
        match schema {
            SchemaVersion::V1 => canonicalize_graph(graph).map(|result| result.digest()),
            SchemaVersion::V2 => {
                canonicalize_graph_v2(graph).map(|result| result.digest().as_digest())
            }
        }
        .map_err(SessionError::Canonicalize)
    })
}

fn cached_projection(
    cache: &ProjectionCache,
    key: ProjectionKey,
    project: impl FnOnce() -> Result<Sha256Digest, SessionError>,
) -> Result<Sha256Digest, SessionError> {
    if let Some(digest) = cache.lock().ok().and_then(|entries| {
        entries
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, digest)| *digest)
    }) {
        return Ok(digest);
    }
    let digest = project()?;
    if let Ok(mut entries) = cache.lock()
        && !entries.iter().any(|(candidate, _)| *candidate == key)
    {
        if entries.len() >= MAX_RETAINED_PROJECTIONS {
            entries.pop_front();
        }
        entries.push_back((key, digest));
    }
    Ok(digest)
}

fn prepare_expansion(
    graph: &WorkspaceGraph,
    limits: PreparationLimits,
) -> Result<FragmentDigestMap, SessionError> {
    let mut digests = BTreeMap::new();
    let mut sizes = BTreeMap::new();
    for (key, fragment) in graph.fragments() {
        let canonical = canonicalize_fragment(fragment).map_err(SessionError::FragmentDigest)?;
        digests.insert(key.clone(), canonical.digest());
        sizes.insert(
            key.clone(),
            FragmentExpansionCost {
                canonical_bytes: canonical.bytes().len(),
                requirements: fragment.requirements().len(),
                inherited_fields: fragment
                    .requirements()
                    .values()
                    .filter(|requirement| requirement.risk_class().is_none())
                    .count(),
                risk: fragment.risk_class(),
            },
        );
    }
    let mut work = limits.expansion_work;
    let mut bytes = limits.fragment_bytes;
    for surface in graph.surfaces().values() {
        work = work
            .checked_sub(surface.requirements().len())
            .ok_or(SessionError::ExpansionBudget)?;
        work = work
            .checked_sub(surface.fragments().len())
            .ok_or(SessionError::ExpansionBudget)?;
        for pin in surface.fragments() {
            let key = (pin.fragment().clone(), pin.revision());
            if let Some(cost) = sizes.get(&key) {
                let journey_risk = graph
                    .journeys()
                    .get(surface.journey())
                    .ok_or(SessionError::Expand(ResolutionError::Expansion))?
                    .risk_class();
                let prefix_bytes = pin.prefix().map_or(0, |prefix| prefix.as_str().len() + 1);
                let projected_bytes = cost
                    .projected_bytes(prefix_bytes, journey_risk)
                    .ok_or(SessionError::FragmentByteBudget)?;
                bytes = bytes
                    .checked_sub(projected_bytes)
                    .ok_or(SessionError::FragmentByteBudget)?;
                work = work
                    .checked_sub(cost.requirements)
                    .ok_or(SessionError::ExpansionBudget)?;
            }
        }
    }
    Ok(digests)
}

struct FragmentExpansionCost {
    canonical_bytes: usize,
    requirements: usize,
    inherited_fields: usize,
    risk: RiskClass,
}

impl FragmentExpansionCost {
    fn projected_bytes(&self, prefix_bytes: usize, journey_risk: RiskClass) -> Option<usize> {
        let risk_label = self.risk.max(journey_risk).as_str();
        let risk_field_bytes = b",\"risk_class\":\"\"".len() + risk_label.len();
        self.canonical_bytes
            .checked_add(self.requirements.checked_mul(prefix_bytes)?)?
            .checked_add(self.inherited_fields.checked_mul(risk_field_bytes)?)
    }
}

fn check_profile_budget(graph: &WorkspaceGraph, limit: usize) -> Result<(), SessionError> {
    let mut profile_maxima = BTreeMap::new();
    for ((id, _), profile) in graph.profiles() {
        let combinations = profile
            .dimensions()
            .values()
            .try_fold(1_usize, |count, dimension| {
                count
                    .checked_mul(dimension.values().len())
                    .filter(|count| *count <= limit)
            })
            .ok_or(SessionError::ProfileBudget)?;
        if combinations > limit {
            return Err(SessionError::ProfileBudget);
        }
        let max = profile_maxima.entry(id).or_insert(combinations);
        *max = (*max).max(combinations);
    }
    for policy in graph.policies().values() {
        let mut combinations = 1_usize;
        for id in policy.profiles() {
            if let Some(&count) = profile_maxima.get(id) {
                combinations = combinations
                    .checked_mul(count)
                    .filter(|count| *count <= limit)
                    .ok_or(SessionError::ProfileBudget)?;
            }
        }
        if combinations > limit {
            return Err(SessionError::ProfileBudget);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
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

    pub(crate) fn prepared_graph_variants() -> Result<Vec<PreparedSession>, Box<dyn Error>> {
        let repository = example()?;
        let root = repository.path();
        let request = SessionRequest::new(None, "2026-01-02T03:04:05Z".parse()?);
        let projections = Mutex::new(VecDeque::new());
        let graphs = Mutex::new(PreparationCache::new());
        let first = prepare_with_caches(&request, root, &projections, &graphs)?;
        let warm_request = SessionRequest::new(None, "2026-01-02T03:05:05Z".parse()?);
        let warm = prepare_with_caches(&warm_request, root, &projections, &graphs)?;
        assert_eq!(warm.finalized(), first.finalized());
        assert_eq!(warm.evaluation_time(), warm_request.evaluation_time());
        assert_eq!(graphs.lock().map_err(|_| "graph cache lock")?.len(), 1);

        let restricted = request.clone().with_limits(PreparationLimits {
            expansion_work: 0,
            ..PreparationLimits::default()
        });
        assert!(matches!(
            prepare_with_caches(&restricted, root, &projections, &graphs),
            Err(SessionError::ExpansionBudget)
        ));
        let first_fragment = first
            .finalized()
            .graph()
            .fragments()
            .values()
            .next()
            .ok_or("fixture fragment")?;
        let old_fragment_digest = canonicalize_fragment(first_fragment)?.digest().to_string();
        let mut variants = vec![first];
        for (name, before, after) in [
            (
                "eqm/contracts/participation.signup.identifier.toml",
                "targets = [\"android\", \"ios\"]",
                "targets = [\"android\"]",
            ),
            (
                "eqm/profiles/audience.default.toml",
                "region = \"us\"",
                "region = \"eu\"",
            ),
            (
                "eqm/contracts/auth.otp_entry.toml",
                "title = \"OTP entry\"",
                "title = \"Updated OTP entry\"",
            ),
            (
                "eqm/policies/consumer.critical_flow.toml",
                "minimum_count = 1",
                "minimum_count = 2",
            ),
        ] {
            let path = root.join(name);
            let original = fs::read_to_string(&path)?;
            assert!(original.contains(before));
            fs::write(path, original.replace(before, after))?;
            if name.ends_with("auth.otp_entry.toml") {
                let loaded = eqm_manifest::load_workspace(root, None)?;
                let fragment = loaded
                    .graph_input()
                    .fragments
                    .first()
                    .ok_or("updated fixture fragment")?;
                let digest = canonicalize_fragment(fragment)?.digest().to_string();
                assert_ne!(digest, old_fragment_digest);
                let path = root.join("eqm/contracts/auth.signup.otp.toml");
                let source = fs::read_to_string(&path)?;
                assert!(source.contains(&old_fragment_digest));
                fs::write(path, source.replace(&old_fragment_digest, &digest))?;
            }
            let prepared = prepare_with_caches(&request, root, &projections, &graphs)?;
            let reference =
                prepare_with_projection_cache(&request, root, &Mutex::new(VecDeque::new()))?;
            assert_eq!(prepared, reference);
            assert_ne!(
                prepared.finalized(),
                variants.last().ok_or("previous graph")?.finalized()
            );
            variants.push(prepared);
            assert_eq!(
                graphs.lock().map_err(|_| "graph cache lock")?.len(),
                variants.len()
            );
        }
        Ok(variants)
    }

    #[test]
    fn prepared_graph_cache_matches_reference_and_invalidates_authored_dependencies()
    -> Result<(), Box<dyn Error>> {
        assert_eq!(prepared_graph_variants()?.len(), 5);
        Ok(())
    }

    #[test]
    fn projection_cache_reuses_only_the_exact_schema_and_source_and_is_bounded()
    -> Result<(), Box<dyn Error>> {
        let cache = Mutex::new(VecDeque::new());
        let input = Sha256Digest::hash_content(b"captured sources");
        let changed = Sha256Digest::hash_content(b"changed sources");
        let digest = Sha256Digest::hash_content(b"first projection");
        let updated = Sha256Digest::hash_content(b"another projection");
        let key = (SchemaVersion::V1, input);
        assert_eq!(cached_projection(&cache, key, || Ok(digest))?, digest);
        assert_eq!(cached_projection(&cache, key, || Ok(updated))?, digest);
        for key in [(SchemaVersion::V2, input), (SchemaVersion::V1, changed)] {
            assert_eq!(cached_projection(&cache, key, || Ok(updated))?, updated);
        }
        for entry in 0..MAX_RETAINED_PROJECTIONS {
            let identity = Sha256Digest::hash_content(&entry.to_be_bytes());
            cached_projection(&cache, (SchemaVersion::V1, identity), || Ok(updated))?;
        }
        assert_eq!(
            cache.lock().map_err(|_| "cache lock")?.len(),
            MAX_RETAINED_PROJECTIONS
        );
        assert_eq!(cached_projection(&cache, key, || Ok(updated))?, updated);
        Ok(())
    }

    #[test]
    fn projection_cache_tracks_authored_bytes_and_preserves_ingress_limits()
    -> Result<(), Box<dyn Error>> {
        let repository = example()?;
        let root = repository.path();
        let cache = Mutex::new(VecDeque::new());
        let request = SessionRequest::new(
            Some(RepoPath::new("eqm.toml")?),
            "2026-01-02T03:04:05Z".parse()?,
        );
        let first = prepare_with_projection_cache(&request, root, &cache)?;
        let warm = prepare_with_projection_cache(&request, root, &cache)?;
        assert_eq!(first, warm);
        assert_eq!(cache.lock().map_err(|_| "cache lock")?.len(), 1);
        assert_eq!(
            warm.workspace_digest(),
            canonicalize_graph_v2(warm.finalized().graph())?
                .digest()
                .as_digest()
        );
        let defaults = PreparationLimits::default();
        let restricted = request.clone().with_limits(PreparationLimits {
            workspace: WorkspaceLoadLimits {
                bytes: 1,
                ..defaults.workspace
            },
            ..defaults
        });
        assert!(matches!(
            prepare_with_projection_cache(&restricted, root, &cache),
            Err(SessionError::Load(LoadError::Config(
                eqm_manifest::ConfigError::TotalBytesExceeded
            )))
        ));
        for name in [
            "eqm.toml",
            "eqm.lock",
            "eqm/contracts/auth.signup.identifier.toml",
        ] {
            let path = root.join(name);
            let original = fs::read_to_string(&path)?;
            fs::write(path, format!("{original}\n# A distinct authored source\n"))?;
            assert_eq!(
                prepare_with_projection_cache(&request, root, &cache)?.workspace_digest(),
                first.workspace_digest()
            );
        }
        assert_eq!(cache.lock().map_err(|_| "cache lock")?.len(), 4);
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
    fn preparation_rejects_budget_overruns_without_returning_partial_scope()
    -> Result<(), Box<dyn Error>> {
        let repository = example()?;
        let root = repository.path();
        let request = SessionRequest::new(
            Some(RepoPath::new("eqm.toml")?),
            "2026-01-02T03:04:05Z".parse()?,
        );
        let defaults = PreparationLimits::default();
        let admitted = prepare(&request, root)?;
        assert_eq!(
            admitted.workspace_digest(),
            prepare(&request.clone().with_limits(defaults), root)?.workspace_digest()
        );
        let tiny_bytes = WorkspaceLoadLimits {
            bytes: 1,
            ..defaults.workspace
        };
        assert!(matches!(
            prepare(
                &request.clone().with_limits(PreparationLimits {
                    workspace: tiny_bytes,
                    ..defaults
                }),
                root
            ),
            Err(SessionError::Load(LoadError::Config(
                eqm_manifest::ConfigError::TotalBytesExceeded
            )))
        ));
        let shallow = WorkspaceLoadLimits {
            traversal: eqm_manifest::confined::WorkspaceWalkLimits {
                depth: 1,
                ..defaults.workspace.traversal
            },
            ..defaults.workspace
        };
        assert!(matches!(
            prepare(
                &request.clone().with_limits(PreparationLimits {
                    workspace: shallow,
                    ..defaults
                }),
                root
            ),
            Err(SessionError::Load(LoadError::Discovery(
                eqm_manifest::DiscoveryError::DepthLimit
            )))
        ));
        assert!(matches!(
            prepare(
                &request.clone().with_limits(PreparationLimits {
                    expansion_work: 0,
                    ..defaults
                }),
                root
            ),
            Err(SessionError::ExpansionBudget)
        ));
        assert!(matches!(
            prepare(
                &request.clone().with_limits(PreparationLimits {
                    fragment_bytes: 0,
                    ..defaults
                }),
                root
            ),
            Err(SessionError::FragmentByteBudget)
        ));
        assert!(matches!(
            prepare(
                &request.with_limits(PreparationLimits {
                    profile_combinations: 1,
                    ..defaults
                }),
                root
            ),
            Err(SessionError::ProfileBudget)
        ));
        Ok(())
    }

    #[test]
    fn prefixed_fragment_copy_cost_charges_each_inserted_id_prefix() -> Result<(), Box<dyn Error>> {
        let fixture = example()?;
        let root = fixture.path();
        let pinned_surface = root.join("eqm/contracts/auth.signup.otp.toml");
        let mut content = fs::read_to_string(&pinned_surface)?;
        content.push_str("\nprefix = \"longprefix\"\n");
        fs::write(pinned_surface, content)?;
        let participation = root.join("eqm/contracts/participation.signup.otp_six_digits.toml");
        let content = fs::read_to_string(&participation)?;
        fs::write(
            participation,
            content.replace("#six_decimal_digits", "#longprefix_six_decimal_digits"),
        )?;
        let loaded = eqm_manifest::load_workspace(root, None)?;
        let source_map = loaded.source_map().clone();
        let graph = resolve_graph(loaded.into_graph_input(), &source_map)?;
        let surface = graph
            .surfaces()
            .values()
            .find(|surface| surface.fragments().iter().any(|pin| pin.prefix().is_some()))
            .ok_or("prefixed surface")?;
        let pin = surface.fragments().iter().next().ok_or("fragment pin")?;
        let prefix = pin.prefix().ok_or("pin prefix")?;
        let fragment = graph
            .fragments()
            .get(&(pin.fragment().clone(), pin.revision()))
            .ok_or("fragment")?;
        let journey_risk = graph
            .journeys()
            .get(surface.journey())
            .ok_or("journey")?
            .risk_class();
        let cost = FragmentExpansionCost {
            canonical_bytes: canonicalize_fragment(fragment)?.bytes().len(),
            requirements: fragment.requirements().len(),
            inherited_fields: fragment
                .requirements()
                .values()
                .filter(|requirement| requirement.risk_class().is_none())
                .count(),
            risk: fragment.risk_class(),
        };
        let unprefixed = cost
            .projected_bytes(0, journey_risk)
            .ok_or("base byte charge")?;
        let exact = unprefixed + (prefix.as_str().len() + 1) * fragment.requirements().len();
        for fragment_bytes in [unprefixed, exact - 1] {
            assert!(matches!(
                prepare_expansion(
                    &graph,
                    PreparationLimits {
                        fragment_bytes,
                        ..PreparationLimits::default()
                    }
                ),
                Err(SessionError::FragmentByteBudget)
            ));
        }
        assert!(
            prepare_expansion(
                &graph,
                PreparationLimits {
                    fragment_bytes: exact,
                    ..PreparationLimits::default()
                }
            )
            .is_ok()
        );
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
    fn small_profile_declarations_cannot_multiply_past_the_default_budget()
    -> Result<(), Box<dyn Error>> {
        let repository = example()?;
        let root = repository.path();
        let profile = root.join("eqm/profiles/audience.default.toml");
        let mut text = fs::read_to_string(&profile)?;
        use std::fmt::Write as _;
        for number in 0..11 {
            writeln!(text, "dimension{number} = \"left\"")?;
        }
        for number in 0..11 {
            writeln!(
                text,
                "\n[[dimensions]]\nid = \"dimension{number}\"\nvalues = [\"left\", \"right\"]"
            )?;
        }
        fs::write(profile, &text)?;
        fs::write(
            root.join("eqm/profiles/audience.second.toml"),
            text.replace("audience.default", "audience.second"),
        )?;
        let policy = root.join("eqm/policies/consumer.critical_flow.toml");
        let policy_text = fs::read_to_string(&policy)?.replace(
            "profiles = [\"audience.default\"]",
            "profiles = [\"audience.default\", \"audience.second\"]",
        );
        fs::write(policy, policy_text)?;
        let request = SessionRequest::new(None, "2026-01-02T03:04:05Z".parse()?);
        assert!(matches!(
            prepare(&request, root),
            Err(SessionError::ProfileBudget)
        ));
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

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn preparing_an_inspection_does_not_initialize_generated_evidence() -> Result<(), Box<dyn Error>>
    {
        let fixture = example()?;
        let generated = fixture.path().join(".eqm");
        let request = SessionRequest::new(None, "2026-01-02T03:04:05Z".parse()?);
        let session = prepare(&request, fixture.path())?;
        assert!(session.evidence_store()?.is_none());
        assert!(!generated.exists());

        fs::create_dir(&generated)?;
        assert!(session.evidence_store()?.is_none());
        assert!(fs::read_dir(&generated)?.next().is_none());

        use std::os::unix::fs::DirBuilderExt;
        let partial = generated.join("store");
        fs::DirBuilder::new().mode(0o700).create(&partial)?;
        assert!(matches!(
            session.evidence_store(),
            Err(crate::storage::StoreRootError::IncompleteLayout)
        ));
        assert!(fs::read_dir(partial)?.next().is_none());
        Ok(())
    }
}
