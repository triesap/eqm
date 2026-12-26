//! Repository-bound workspace configuration selection.

use crate::confined::{
    ConfinedReadError, WorkspaceEntryKind, WorkspaceWalkLimits, workspace_entries,
};
use crate::{ParseError, dto::WorkspaceDto, dto::v2::WorkspaceV2Dto, parse_toml};
use eqm_domain::{RepoPath, SchemaKind, SchemaUri, SchemaVersion, Sha256Digest, SourceName};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};

/// One selected and strictly decoded workspace configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceConfig {
    repository_root: PathBuf,
    config_path: PathBuf,
    dto: WorkspaceDto,
    v2: Option<WorkspaceV2Dto>,
}

impl WorkspaceConfig {
    /// Returns the canonical VCS root.
    #[must_use]
    pub fn repository_root(&self) -> &Path {
        &self.repository_root
    }
    /// Returns the canonical selected config path.
    #[must_use]
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }
    /// Returns the strict source DTO.
    #[must_use]
    pub const fn dto(&self) -> &WorkspaceDto {
        &self.dto
    }

    /// Returns the explicit v2 workspace document, if this config declared one.
    #[must_use]
    pub const fn workspace_v2(&self) -> Option<&WorkspaceV2Dto> {
        self.v2.as_ref()
    }
}

/// Selects the one workspace config within the nearest VCS boundary.
pub fn select_workspace_config(
    start: &Path,
    explicit: Option<&RepoPath>,
) -> Result<WorkspaceConfig, ConfigError> {
    let mut remaining = crate::confined::MAX_INGRESS_BATCH_BYTES;
    select_workspace_config_bounded(
        start,
        explicit,
        WorkspaceWalkLimits::default(),
        &mut remaining,
    )
    .map(|(config, _)| config)
}

pub(crate) fn select_workspace_config_bounded(
    start: &Path,
    explicit: Option<&RepoPath>,
    limits: WorkspaceWalkLimits,
    remaining_bytes: &mut usize,
) -> Result<(WorkspaceConfig, Sha256Digest), ConfigError> {
    let start = fs::canonicalize(start).map_err(|_| ConfigError::StartUnavailable)?;
    let start_dir = if start.is_file() {
        start.parent().ok_or(ConfigError::StartUnavailable)?
    } else {
        &start
    };
    let repository_root = find_repository_root(start_dir)?;
    let config_path = if let Some(relative) = explicit {
        let candidate = repository_root.join(relative.as_str());
        if fs::symlink_metadata(&candidate)
            .map_err(|_| ConfigError::ConfigUnavailable)?
            .file_type()
            .is_symlink()
        {
            return Err(ConfigError::SymlinkConfig);
        }
        let canonical = fs::canonicalize(&candidate).map_err(|_| ConfigError::ConfigUnavailable)?;
        if !canonical.starts_with(&repository_root) {
            return Err(ConfigError::OutsideRepository);
        }
        candidate
    } else {
        let found =
            workspace_entries(&repository_root, &repository_root, limits).map_err(|error| {
                match error {
                    ConfinedReadError::TooManyEntries => ConfigError::DiscoveryLimit,
                    ConfinedReadError::TooDeep => ConfigError::DiscoveryDepth,
                    _ => ConfigError::Discovery,
                }
            })?;
        let mut selected = None;
        for (path, kind) in found {
            if path.file_name().is_none_or(|name| name != "eqm.toml") {
                continue;
            }
            if kind == WorkspaceEntryKind::Symlink {
                return Err(ConfigError::SymlinkConfig);
            }
            if kind != WorkspaceEntryKind::RegularFile {
                return Err(ConfigError::ConfigUnavailable);
            }
            if selected.replace(path).is_some() {
                return Err(ConfigError::MultipleConfigs);
            }
        }
        selected.ok_or(ConfigError::ConfigUnavailable)?
    };
    let relative = config_path
        .strip_prefix(&repository_root)
        .map_err(|_| ConfigError::OutsideRepository)?;
    let source = SourceName::new(relative.to_string_lossy().replace('\\', "/"))
        .map_err(|_| ConfigError::InvalidSourceName)?;
    let map_read_error = |error| match error {
        crate::confined::ConfinedReadError::Symlink => ConfigError::SymlinkConfig,
        crate::confined::ConfinedReadError::TooLarge => {
            ConfigError::Parse(crate::parse::ParseError::DocumentTooLarge)
        }
        _ => ConfigError::ConfigUnavailable,
    };
    let file =
        crate::confined::ConfinedFile::open(&repository_root, relative).map_err(map_read_error)?;
    if file.byte_len() > *remaining_bytes as u64 {
        return Err(ConfigError::TotalBytesExceeded);
    }
    let bytes = file
        .read(crate::parse::MAX_DOCUMENT_BYTES, remaining_bytes)
        .map_err(map_read_error)?;
    let parsed = parse_toml(source, &bytes).map_err(ConfigError::Parse)?;
    crate::validation::validate_table(parsed.root(), 1).map_err(ConfigError::ValueBudget)?;
    let probe: SchemaProbe =
        toml::from_str(parsed.text()).map_err(|_| ConfigError::InvalidConfig)?;
    let schema: SchemaUri = probe
        .schema
        .parse()
        .map_err(|_| ConfigError::InvalidConfig)?;
    if schema.kind() != SchemaKind::Workspace {
        return Err(ConfigError::InvalidConfig);
    }
    // Decode under the exact declared version's field rules; a v2 document is
    // never read with v1 semantics and vice versa.
    let (dto, v2) = match schema.version() {
        SchemaVersion::V1 => {
            let dto: WorkspaceDto =
                toml::from_str(parsed.text()).map_err(|_| ConfigError::InvalidConfig)?;
            (dto, None)
        }
        SchemaVersion::V2 => {
            let v2: WorkspaceV2Dto =
                toml::from_str(parsed.text()).map_err(|_| ConfigError::InvalidConfig)?;
            let dto = WorkspaceDto {
                schema: v2.schema.clone(),
                contract_sources: v2.contract_sources.clone(),
                binding_sources: v2.binding_sources.clone(),
                policy_sources: v2.policy_sources.clone(),
                profile_sources: v2.profile_sources.clone(),
                runner_sources: v2.runner_sources.clone(),
                waiver_sources: v2.waiver_sources.clone(),
                lockfile: v2.lockfile.clone(),
                generated_root: v2.generated_root.clone(),
                targets: BTreeMap::new(),
                extensions: v2.extensions.clone(),
            };
            (dto, Some(v2))
        }
    };
    validate_declarations(&dto)?;
    Ok((
        WorkspaceConfig {
            repository_root,
            config_path,
            dto,
            v2,
        },
        parsed.content_digest(),
    ))
}

#[derive(Deserialize)]
struct SchemaProbe {
    schema: String,
}

fn find_repository_root(start: &Path) -> Result<PathBuf, ConfigError> {
    start
        .ancestors()
        .find(|path| path.join(".git").exists())
        .map(Path::to_path_buf)
        .ok_or(ConfigError::RepositoryNotFound)
}

fn validate_declarations(dto: &WorkspaceDto) -> Result<(), ConfigError> {
    let schema: SchemaUri = dto.schema.parse().map_err(|_| ConfigError::InvalidConfig)?;
    // Workspace discovery accepts only an explicit workspace schema URI. Both
    // v1 and the additive v2 workspace family are explicit; an unsupported or
    // wrong-kind version still fails rather than decoding under another
    // version's field rules.
    if schema.kind() != SchemaKind::Workspace
        || !matches!(schema.version(), SchemaVersion::V1 | SchemaVersion::V2)
    {
        return Err(ConfigError::InvalidConfig);
    }
    if dto.contract_sources.is_empty()
        || dto.binding_sources.is_empty()
        || dto.policy_sources.is_empty()
        || dto.profile_sources.is_empty()
        || dto.runner_sources.is_empty()
        || dto.waiver_sources.is_empty()
    {
        return Err(ConfigError::SourceClassRequired);
    }
    if dto
        .generated_root
        .as_deref()
        .is_some_and(|value| value != ".eqm")
    {
        return Err(ConfigError::InvalidGeneratedRoot);
    }
    Ok(())
}

/// Workspace selection or decoding failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfigError {
    /// Start path was unavailable.
    StartUnavailable,
    /// No containing VCS boundary existed.
    RepositoryNotFound,
    /// Default or explicit config was unavailable.
    ConfigUnavailable,
    /// Default discovery found more than one config.
    MultipleConfigs,
    /// A config resolved outside the repository.
    OutsideRepository,
    /// A config path was a symlink.
    SymlinkConfig,
    /// Directory traversal failed.
    Discovery,
    /// Config discovery exceeded its cumulative entry budget.
    DiscoveryLimit,
    /// Config discovery exceeded its nesting budget.
    DiscoveryDepth,
    /// Source-name conversion failed.
    InvalidSourceName,
    /// Bounded TOML parsing failed.
    Parse(ParseError),
    /// Loading the configuration would exceed the workspace byte budget.
    TotalBytesExceeded,
    /// A parsed configuration value exceeded its structural budget.
    ValueBudget(crate::ValidationErrorKind),
    /// Strict workspace DTO decoding failed.
    InvalidConfig,
    /// One required source class was empty.
    SourceClassRequired,
    /// Generated root differed from `.eqm`.
    InvalidGeneratedRoot,
}

impl Display for ConfigError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}
impl Error for ConfigError {}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/workspace.schema.json"
contract_sources = ["eqm/contracts/**/*.toml"]
binding_sources = ["eqm/bindings/**/*.toml"]
policy_sources = ["eqm/policies/**/*.toml"]
profile_sources = ["eqm/profiles/**/*.toml"]
runner_sources = ["eqm/runners/**/*.toml"]
waiver_sources = ["eqm/waivers/**/*.toml"]
"#;

    fn repository() -> Result<tempfile::TempDir, Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join(".git"))?;
        fs::write(directory.path().join("eqm.toml"), CONFIG)?;
        Ok(directory)
    }

    #[test]
    fn nested_configuration_value_is_rejected_before_dto_conversion() -> Result<(), Box<dyn Error>>
    {
        let repository = repository()?;
        let root = repository.path();
        let nested = format!(
            "{CONFIG}\n[extensions{}]\nleaf = true\n",
            ".nested".repeat(65)
        );
        fs::write(root.join("eqm.toml"), nested)?;
        assert!(matches!(
            select_workspace_config(root, None),
            Err(ConfigError::ValueBudget(
                crate::ValidationErrorKind::NestingExceeded
            ))
        ));
        Ok(())
    }

    #[test]
    fn default_and_explicit_selection_stay_in_nearest_repository() -> Result<(), Box<dyn Error>> {
        let repository = repository()?;
        fs::create_dir_all(repository.path().join("src/nested"))?;
        let selected = select_workspace_config(&repository.path().join("src/nested"), None)?;
        assert_eq!(selected.config_path(), repository.path().join("eqm.toml"));
        let explicit = RepoPath::new("eqm.toml")?;
        assert_eq!(
            select_workspace_config(repository.path(), Some(&explicit))?.config_path(),
            selected.config_path()
        );
        Ok(())
    }

    #[test]
    fn duplicate_nested_configs_fail_deterministically() -> Result<(), Box<dyn Error>> {
        let repository = repository()?;
        fs::create_dir(repository.path().join("nested"))?;
        fs::write(repository.path().join("nested/eqm.toml"), CONFIG)?;
        assert!(matches!(
            select_workspace_config(repository.path(), None),
            Err(ConfigError::MultipleConfigs)
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn confined_config_rejects_aliased_parents_and_oversized_input() -> Result<(), Box<dyn Error>> {
        let repository = repository()?;
        let root = repository.path();
        fs::create_dir(root.join("real"))?;
        fs::write(root.join("real/config.toml"), CONFIG)?;
        std::os::unix::fs::symlink(root.join("real"), root.join("alias"))?;
        assert!(matches!(
            select_workspace_config(root, Some(&RepoPath::new("alias/config.toml")?)),
            Err(ConfigError::SymlinkConfig)
        ));
        fs::File::create(root.join("eqm.toml"))?
            .set_len(crate::parse::MAX_DOCUMENT_BYTES as u64 + 1)?;
        assert!(matches!(
            select_workspace_config(root, None),
            Err(ConfigError::Parse(
                crate::parse::ParseError::DocumentTooLarge
            ))
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn confined_config_keeps_the_discovered_name_for_the_read() -> Result<(), Box<dyn Error>> {
        let repository = repository()?;
        let root = repository.path().canonicalize()?;
        let paths: Vec<_> = workspace_entries(&root, &root, WorkspaceWalkLimits::default())?
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(paths, [root.join("eqm.toml")]);
        fs::rename(&paths[0], root.join("replacement.toml"))?;
        std::os::unix::fs::symlink(root.join("replacement.toml"), &paths[0])?;
        let relative = paths[0].strip_prefix(&root)?;
        assert!(matches!(
            crate::confined::read_confined(&root, relative, crate::parse::MAX_DOCUMENT_BYTES),
            Err(crate::confined::ConfinedReadError::Symlink)
        ));
        Ok(())
    }

    #[test]
    fn unsupported_version_and_wrong_kind_workspace_uris_fail_closed() -> Result<(), Box<dyn Error>>
    {
        let repository = repository()?;
        // Only the URI changes; the remaining v1 fields stay valid. A v3 or
        // wrong-kind declaration must not be read with v1 semantics. The
        // additive v2 workspace family is exercised separately.
        for schema in [
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v3/manifest/workspace.schema.json",
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/workspace.schema.json",
            "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/lock.schema.json",
        ] {
            let declared = CONFIG.replace(
                "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/workspace.schema.json",
                schema,
            );
            fs::write(repository.path().join("eqm.toml"), declared)?;
            assert!(
                matches!(
                    select_workspace_config(repository.path(), None),
                    Err(ConfigError::InvalidConfig)
                ),
                "accepted workspace schema {schema}"
            );
        }
        Ok(())
    }

    #[test]
    fn missing_vcs_and_empty_source_classes_fail() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        assert!(matches!(
            select_workspace_config(directory.path(), None),
            Err(ConfigError::RepositoryNotFound)
        ));
        let repository = repository()?;
        fs::write(
            repository.path().join("eqm.toml"),
            CONFIG.replace(
                "contract_sources = [\"eqm/contracts/**/*.toml\"]",
                "contract_sources = []",
            ),
        )?;
        assert!(matches!(
            select_workspace_config(repository.path(), None),
            Err(ConfigError::SourceClassRequired)
        ));
        Ok(())
    }
}
