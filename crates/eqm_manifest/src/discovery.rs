//! Deterministic lexical discovery of authored manifest sources.

use crate::WorkspaceConfig;
use crate::confined::{
    ConfinedReadError, WorkspaceEntryKind, WorkspaceWalkLimits, workspace_entries,
};
use eqm_domain::RepoPath;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::path::{Component, Path};
use unicode_normalization::UnicodeNormalization;

/// One closed authored source class.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SourceClass {
    /// Capabilities, journeys, surfaces, and fragments.
    Contract,
    /// Target binding documents.
    Binding,
    /// Policy documents.
    Policy,
    /// Profile documents.
    Profile,
    /// Runner documents.
    Runner,
    /// Waiver documents.
    Waiver,
}

/// One repository-relative source selected for exactly one source class.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredSource {
    class: SourceClass,
    path: RepoPath,
}

impl DiscoveredSource {
    pub(crate) fn new(class: SourceClass, path: RepoPath) -> Self {
        Self { class, path }
    }

    /// Returns the source class.
    #[must_use]
    pub const fn class(&self) -> SourceClass {
        self.class
    }

    /// Returns the normalized repository-relative path.
    #[must_use]
    pub const fn path(&self) -> &RepoPath {
        &self.path
    }
}

/// Expands every configured source class in stable repository-path order.
pub fn discover_sources(config: &WorkspaceConfig) -> Result<Vec<DiscoveredSource>, DiscoveryError> {
    discover_sources_bounded(config, WorkspaceWalkLimits::default())
}

pub(crate) fn discover_sources_bounded(
    config: &WorkspaceConfig,
    limits: WorkspaceWalkLimits,
) -> Result<Vec<DiscoveredSource>, DiscoveryError> {
    let config_directory = config
        .config_path()
        .parent()
        .ok_or(DiscoveryError::InvalidConfigDirectory)?;
    let classes = [
        (
            SourceClass::Contract,
            config.dto().contract_sources.as_slice(),
        ),
        (
            SourceClass::Binding,
            config.dto().binding_sources.as_slice(),
        ),
        (SourceClass::Policy, config.dto().policy_sources.as_slice()),
        (
            SourceClass::Profile,
            config.dto().profile_sources.as_slice(),
        ),
        (SourceClass::Runner, config.dto().runner_sources.as_slice()),
        (SourceClass::Waiver, config.dto().waiver_sources.as_slice()),
    ];
    let matchers = classes
        .into_iter()
        .map(|(class, patterns)| Ok((class, build_matcher(patterns)?)))
        .collect::<Result<Vec<_>, DiscoveryError>>()?;

    let candidates = workspace_entries(config.repository_root(), config_directory, limits)
        .map_err(|error| match error {
            ConfinedReadError::TooManyEntries => DiscoveryError::EntryLimit,
            ConfinedReadError::TooDeep => DiscoveryError::DepthLimit,
            _ => DiscoveryError::Filesystem,
        })?;

    let mut portable_paths = BTreeMap::<Box<str>, RepoPath>::new();
    let mut discovered = Vec::new();
    for (absolute, kind) in candidates {
        let relative_to_config = absolute
            .strip_prefix(config_directory)
            .map_err(|_| DiscoveryError::OutsideConfigDirectory)?;
        let match_path = slash_path(relative_to_config)?;
        let matching: Vec<_> = matchers
            .iter()
            .filter_map(|(class, matcher)| matcher.is_match(&match_path).then_some(*class))
            .collect();
        if matching.is_empty() {
            continue;
        }
        if matching.len() != 1 {
            return Err(DiscoveryError::MultipleSourceClasses);
        }
        if kind == WorkspaceEntryKind::Symlink {
            return Err(DiscoveryError::SymlinkSource);
        }
        if kind != WorkspaceEntryKind::RegularFile {
            return Err(DiscoveryError::NonRegularSource);
        }
        let relative = absolute
            .strip_prefix(config.repository_root())
            .map_err(|_| DiscoveryError::OutsideRepository)?;
        let path = RepoPath::new(slash_path(relative)?).map_err(|_| DiscoveryError::InvalidPath)?;
        if let Some(existing) = portable_paths.insert(path.portable_collision_key(), path.clone())
            && existing != path
        {
            return Err(DiscoveryError::PortableCollision);
        }
        discovered.push(DiscoveredSource::new(matching[0], path));
    }
    discovered.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(discovered)
}

fn build_matcher(patterns: &[String]) -> Result<GlobSet, DiscoveryError> {
    let mut normalized = BTreeSet::new();
    for pattern in patterns {
        validate_pattern(pattern)?;
        normalized.insert(pattern);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in normalized {
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .backslash_escape(false)
            .build()
            .map_err(|_| DiscoveryError::InvalidPattern)?;
        builder.add(glob);
    }
    builder.build().map_err(|_| DiscoveryError::InvalidPattern)
}

fn validate_pattern(pattern: &str) -> Result<(), DiscoveryError> {
    if pattern.is_empty()
        || pattern.len() > 1_024
        || pattern.starts_with('/')
        || pattern.starts_with("//")
        || pattern.contains('\\')
        || pattern.chars().any(char::is_control)
        || pattern.nfc().ne(pattern.chars())
    {
        return Err(DiscoveryError::InvalidPattern);
    }
    for (index, segment) in pattern.split('/').enumerate() {
        let bytes = segment.as_bytes();
        let drive =
            index == 0 && matches!(bytes, [letter, b':', ..] if letter.is_ascii_alphabetic());
        if segment.is_empty() || segment == "." || segment == ".." || drive {
            return Err(DiscoveryError::InvalidPattern);
        }
    }
    Ok(())
}

fn slash_path(path: &Path) -> Result<String, DiscoveryError> {
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => segments.push(
                value
                    .to_str()
                    .ok_or(DiscoveryError::InvalidPath)?
                    .to_owned(),
            ),
            _ => return Err(DiscoveryError::InvalidPath),
        }
    }
    Ok(segments.join("/"))
}

/// Deterministic source-discovery failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscoveryError {
    /// The selected config had no parent directory.
    InvalidConfigDirectory,
    /// A glob was non-portable, escaping, malformed, or too large.
    InvalidPattern,
    /// Filesystem enumeration or input failed.
    Filesystem,
    /// Discovery exceeded its cumulative entry budget.
    EntryLimit,
    /// Discovery exceeded its nesting budget.
    DepthLimit,
    /// A discovered path was not normalized and portable.
    InvalidPath,
    /// A candidate escaped the config directory.
    OutsideConfigDirectory,
    /// A discovered file escaped the repository root.
    OutsideRepository,
    /// Authored metadata was a symlink.
    SymlinkSource,
    /// Authored metadata matched a non-regular filesystem entry.
    NonRegularSource,
    /// Two paths collide under portable comparison.
    PortableCollision,
    /// One file matched more than one source class.
    MultipleSourceClasses,
}

impl Display for DiscoveryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for DiscoveryError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::select_workspace_config;
    use std::fs;

    const CONFIG: &str = r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/workspace.schema.json"
contract_sources = ["eqm/contracts/**/*.toml"]
binding_sources = ["eqm/bindings/**/*.toml"]
policy_sources = ["eqm/policies/**/*.toml"]
profile_sources = ["eqm/profiles/**/*.toml"]
runner_sources = ["eqm/runners/**/*.toml"]
waiver_sources = ["eqm/waivers/**/*.toml"]
"#;

    #[test]
    fn traversal_counts_unselected_entries_across_directories() -> Result<(), Box<dyn Error>> {
        let fixture = repository()?;
        let root = fixture.path();
        for name in ["elsewhere/left", "elsewhere/right"] {
            fs::create_dir_all(root.join(name))?;
            for index in 0..5 {
                fs::write(root.join(name).join(format!("ignored-{index}")), b"ignored")?;
            }
        }
        let config = select_workspace_config(root, Some(&RepoPath::new("eqm.toml")?))?;
        let limits = WorkspaceWalkLimits {
            entries: 14,
            depth: 16,
        };
        assert_eq!(
            discover_sources_bounded(&config, limits),
            Err(DiscoveryError::EntryLimit)
        );
        assert!(discover_sources(&config).is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_selected_special_entry_is_rejected_without_opening_it() -> Result<(), Box<dyn Error>> {
        let fixture = repository()?;
        let root = fixture.path();
        let fifo = std::process::Command::new("mkfifo")
            .arg(root.join("eqm/contracts/not-a-file.toml"))
            .status()?;
        assert!(fifo.success());
        let config = select_workspace_config(root, Some(&RepoPath::new("eqm.toml")?))?;
        assert_eq!(
            discover_sources(&config),
            Err(DiscoveryError::NonRegularSource)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_git_marker_cannot_hide_a_workspace_subtree() -> Result<(), Box<dyn Error>> {
        let fixture = repository()?;
        let root = fixture.path();
        std::os::unix::fs::symlink("absent", root.join("eqm/contracts/.git"))?;
        let config = select_workspace_config(root, Some(&RepoPath::new("eqm.toml")?))?;
        assert_eq!(discover_sources(&config), Err(DiscoveryError::Filesystem));
        Ok(())
    }

    fn repository() -> Result<tempfile::TempDir, Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        fs::create_dir(directory.path().join(".git"))?;
        fs::write(directory.path().join("eqm.toml"), CONFIG)?;
        for source in [
            "contracts",
            "bindings",
            "policies",
            "profiles",
            "runners",
            "waivers",
        ] {
            fs::create_dir_all(directory.path().join("eqm").join(source))?;
        }
        Ok(directory)
    }

    #[test]
    fn discovery_is_sorted_and_excludes_generated_and_nested_repositories()
    -> Result<(), Box<dyn Error>> {
        let repository = repository()?;
        fs::write(
            repository.path().join("eqm/contracts/z.toml"),
            "id = 'cap_z'",
        )?;
        fs::write(
            repository.path().join("eqm/contracts/a.toml"),
            "id = 'cap_a'",
        )?;
        fs::create_dir_all(repository.path().join(".eqm/contracts"))?;
        fs::write(
            repository.path().join(".eqm/contracts/ignored.toml"),
            "id = 'ignored'",
        )?;
        fs::create_dir_all(repository.path().join("nested/.git"))?;
        fs::create_dir_all(repository.path().join("nested/eqm/contracts"))?;
        fs::write(
            repository.path().join("nested/eqm/contracts/ignored.toml"),
            "id = 'nested'",
        )?;
        let config = select_workspace_config(repository.path(), None)?;
        let paths: Vec<_> = discover_sources(&config)?
            .into_iter()
            .map(|source| source.path().as_str().to_owned())
            .collect();
        assert_eq!(paths, ["eqm/contracts/a.toml", "eqm/contracts/z.toml"]);
        Ok(())
    }

    #[test]
    fn cross_class_matches_fail() -> Result<(), Box<dyn Error>> {
        let repository = repository()?;
        fs::write(
            repository.path().join("eqm.toml"),
            CONFIG.replace(
                "binding_sources = [\"eqm/bindings/**/*.toml\"]",
                "binding_sources = [\"eqm/contracts/**/*.toml\"]",
            ),
        )?;
        fs::write(
            repository.path().join("eqm/contracts/a.toml"),
            "id = 'cap_same'",
        )?;
        let config = select_workspace_config(repository.path(), None)?;
        assert_eq!(
            discover_sources(&config),
            Err(DiscoveryError::MultipleSourceClasses)
        );
        Ok(())
    }

    #[test]
    fn portable_collisions_and_symlink_sources_fail() -> Result<(), Box<dyn Error>> {
        let repository = repository()?;
        fs::write(
            repository.path().join("eqm/contracts/View.toml"),
            "id = 'cap_upper'",
        )?;
        fs::write(
            repository.path().join("eqm/contracts/view.toml"),
            "id = 'cap_lower'",
        )?;
        let config = select_workspace_config(repository.path(), None)?;
        let entry_count = fs::read_dir(repository.path().join("eqm/contracts"))?.count();
        if entry_count == 2 {
            assert_eq!(
                discover_sources(&config),
                Err(DiscoveryError::PortableCollision)
            );
        }

        fs::remove_file(repository.path().join("eqm/contracts/view.toml"))?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                repository.path().join("eqm/contracts/View.toml"),
                repository.path().join("eqm/contracts/link.toml"),
            )?;
            assert_eq!(
                discover_sources(&config),
                Err(DiscoveryError::SymlinkSource)
            );
        }
        Ok(())
    }

    #[test]
    fn invalid_patterns_fail_before_traversal() -> Result<(), Box<dyn Error>> {
        let repository = repository()?;
        fs::write(
            repository.path().join("eqm.toml"),
            CONFIG.replace("eqm/contracts/**/*.toml", "../outside/**/*.toml"),
        )?;
        let config = select_workspace_config(repository.path(), None)?;
        assert_eq!(
            discover_sources(&config),
            Err(DiscoveryError::InvalidPattern)
        );
        Ok(())
    }
}
