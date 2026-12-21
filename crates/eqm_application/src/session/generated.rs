//! Read-only inspection of the development generated namespace.

use eqm_domain::MAX_RAW_EVIDENCE_BYTES;
use eqm_manifest::confined::{
    ConfinedFile, ConfinedReadError, MAX_INGRESS_ENTRIES, WorkspaceWalkLimits, list_confined,
};
use std::error::Error;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::Path;

/// Extent of the read-only layout and index inspection.
#[derive(Debug, Eq, PartialEq)]
pub enum DevelopmentStateInspection {
    /// The namespace is absent or all supported paths were inspected.
    Complete,
    /// The complete namespace or existing index was unavailable to inspect.
    Incomplete(String),
}

/// Checks supported generated paths and the existing read-only store index.
pub fn inspect_development_state(
    repository: &Path,
) -> Result<DevelopmentStateInspection, Box<dyn Error>> {
    inspect_with_limit(repository, MAX_INGRESS_ENTRIES)
}

fn inspect_with_limit(
    repository: &Path,
    limit: usize,
) -> Result<DevelopmentStateInspection, Box<dyn Error>> {
    inspection_result(inspect_namespace(repository, limit))
}

fn inspection_result(
    result: Result<(), Box<dyn Error>>,
) -> Result<DevelopmentStateInspection, Box<dyn Error>> {
    match result {
        Ok(()) => Ok(DevelopmentStateInspection::Complete),
        Err(error) if incomplete(error.as_ref()) => {
            Ok(DevelopmentStateInspection::Incomplete(error.to_string()))
        }
        Err(error) => Err(error),
    }
}

fn incomplete(error: &(dyn Error + 'static)) -> bool {
    let confined = error.downcast_ref::<ConfinedReadError>();
    if matches!(
        confined,
        Some(
            ConfinedReadError::TooManyEntries
                | ConfinedReadError::TooDeep
                | ConfinedReadError::Changed
        )
    ) || matches!(confined, Some(ConfinedReadError::Io(error)) if error.kind() == ErrorKind::NotFound)
    {
        return true;
    }
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        use crate::storage::sqlite::IndexPublicationError;
        matches!(
            error.downcast_ref::<IndexPublicationError>(),
            Some(
                IndexPublicationError::Busy
                    | IndexPublicationError::InitializationBusy
                    | IndexPublicationError::ReadOnlyWalUnavailable
            )
        )
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    false
}

fn inspect_namespace(repository: &Path, mut remaining: usize) -> Result<(), Box<dyn Error>> {
    let generated = Path::new(".eqm");
    let names = match entries(repository, generated, &mut remaining) {
        Err(ConfinedReadError::Io(error)) if error.kind() == ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    for name in names {
        let area = generated.join(&name);
        match name.to_str() {
            Some("store") => inspect_store(repository, &area, &mut remaining)?,
            Some("work") => inspect_work(
                repository,
                &area,
                &mut remaining,
                WorkspaceWalkLimits::default().depth,
            )?,
            Some("results" | "adapters" | "releases" | "runtime-facts" | "audit") => {
                let files = entries(repository, &area, &mut remaining)?;
                inspect_files(repository, &area, &files)?;
            }
            _ => return Err("unrecognized entry in the generated namespace".into()),
        }
    }
    Ok(())
}

fn inspect_files(repository: &Path, area: &Path, files: &[OsString]) -> Result<(), Box<dyn Error>> {
    for entry in files {
        let file = ConfinedFile::open(repository, &area.join(entry))?;
        match area.file_name().and_then(|name| name.to_str()) {
            // Imports can have arbitrary confined names. A bounded temporary
            // file awaiting atomic installation is also a supported state.
            Some("results") if file.byte_len() > MAX_RAW_EVIDENCE_BYTES as u64 => {
                return Err(ConfinedReadError::TooLarge.into());
            }
            Some("adapters") => {
                require_digest(entry.to_str())?;
                if file.byte_len() > eqm_runner::MAX_ADAPTER_EXECUTABLE_BYTES as u64 {
                    return Err(ConfinedReadError::TooLarge.into());
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn entries(
    repository: &Path,
    area: &Path,
    remaining: &mut usize,
) -> Result<Vec<OsString>, ConfinedReadError> {
    let names = list_confined(repository, area, *remaining)?;
    *remaining -= names.len();
    Ok(names)
}

fn require_digest(hex: Option<&str>) -> Result<(), Box<dyn Error>> {
    if hex.is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    }) {
        Ok(())
    } else {
        Err("invalid generated digest filename".into())
    }
}

fn inspect_work(
    repository: &Path,
    area: &Path,
    remaining: &mut usize,
    depth: usize,
) -> Result<(), Box<dyn Error>> {
    let depth = depth.checked_sub(1).ok_or(ConfinedReadError::TooDeep)?;
    for name in entries(repository, area, remaining)? {
        let path = area.join(name);
        match ConfinedFile::open(repository, &path) {
            Ok(_) => {}
            Err(ConfinedReadError::WrongType) => {
                inspect_work(repository, &path, remaining, depth)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn inspect_store(
    repository: &Path,
    area: &Path,
    remaining: &mut usize,
) -> Result<(), Box<dyn Error>> {
    use crate::storage::sqlite::{INDEX_FILE_NAMES, ReadOnlyEvidenceIndex, is_staging_name};
    use crate::storage::{StoreLocation, open_read_only_store};
    use eqm_domain::Sha256Digest;

    let store = open_read_only_store(StoreLocation::Development { repository })?
        .ok_or(ConfinedReadError::Changed)?;
    for name in entries(repository, area, remaining)? {
        let Some(role @ ("objects" | "staging" | "index")) = name.to_str() else {
            return Err("unrecognized evidence store directory".into());
        };
        let directory = area.join(&name);
        for entry in entries(repository, &directory, remaining)? {
            ConfinedFile::open(repository, &directory.join(&entry))?;
            let valid = entry.to_str().is_some_and(|text| match role {
                "objects" => text
                    .parse::<Sha256Digest>()
                    .is_ok_and(|digest| digest.to_string() == text),
                "staging" => is_staging_name(text.as_bytes(), b"stage-", false),
                _ => {
                    INDEX_FILE_NAMES.contains(&text)
                        || is_staging_name(text.as_bytes(), b"stage-index-", true)
                }
            });
            if !valid {
                return Err(format!("unrecognized evidence store {role} entry").into());
            }
        }
    }
    ReadOnlyEvidenceIndex::open(&store)?;
    Ok(())
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
)))]
fn inspect_store(_: &Path, _: &Path, _: &mut usize) -> Result<(), Box<dyn Error>> {
    Err(crate::storage::StoreRootError::UnsupportedHost.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_retained_namespace_over_budget_is_incomplete() -> Result<(), Box<dyn Error>> {
        let checkout = tempfile::tempdir()?;
        let root = checkout.path().canonicalize()?;
        fs::create_dir_all(root.join(".eqm/work/binding.a/specification"))?;
        let path = root.join(".eqm/work/binding.a/specification/result.json");
        fs::write(&path, "retained")?;
        assert!(matches!(
            inspect_with_limit(&root, 2)?,
            DevelopmentStateInspection::Incomplete(_)
        ));
        assert_eq!(
            inspect_with_limit(&root, 16)?,
            DevelopmentStateInspection::Complete
        );
        assert_eq!(fs::read_to_string(path)?, "retained");
        Ok(())
    }

    #[test]
    fn publication_between_listing_and_file_open_is_incomplete() -> Result<(), Box<dyn Error>> {
        let checkout = tempfile::tempdir()?;
        let root = checkout.path().canonicalize()?;
        let area = Path::new(".eqm/results");
        let directory = root.join(area);
        fs::create_dir_all(&directory)?;
        let stage = tempfile::NamedTempFile::new_in(&directory)?;
        let files = entries(&root, area, &mut 2)?;
        let installed = directory.join("imported-evidence.json");
        stage.persist(&installed)?;
        assert!(matches!(
            inspection_result(inspect_files(&root, area, &files))?,
            DevelopmentStateInspection::Incomplete(_)
        ));
        assert!(installed.is_file());
        assert_eq!(
            inspect_development_state(&root)?,
            DevelopmentStateInspection::Complete
        );
        Ok(())
    }
}
