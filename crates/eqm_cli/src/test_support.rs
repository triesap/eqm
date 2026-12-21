//! Test-only materialization of the public Android/iOS example.

use std::error::Error;
use std::fs;
use std::path::Path;

pub(crate) fn schema_validator(
    uri: eqm_domain::SchemaUri,
) -> Result<jsonschema::Validator, Box<dyn Error>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../schemas")
        .join(uri.version().as_str())
        .join(uri.kind().group().as_str())
        .join(format!("{}.schema.json", uri.kind().as_str()));
    let schema = serde_json::from_slice(&fs::read(path)?)?;
    Ok(jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .should_validate_formats(true)
        .build(&schema)?)
}

pub(crate) fn example_repository() -> Result<tempfile::TempDir, Box<dyn Error>> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/android-ios");
    let repository = tempfile::tempdir()?;
    copy_directory(&source, repository.path())?;
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::copy(
        workspace.join("Cargo.toml"),
        repository.path().join("Cargo.toml"),
    )?;
    fs::copy(
        workspace.join("rust-toolchain.toml"),
        repository.path().join("rust-toolchain.toml"),
    )?;
    fs::create_dir(repository.path().join(".git"))?;
    Ok(repository)
}

/// Test-only materialization of the synthetic asymmetric product fixture.
pub(crate) fn asymmetric_repository() -> Result<tempfile::TempDir, Box<dyn Error>> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/asymmetric");
    let repository = tempfile::tempdir()?;
    copy_directory(&source, repository.path())?;
    let head = repository.path().join("GIT_HEAD.fixture");
    if head.exists() {
        let git = repository.path().join(".git");
        fs::create_dir_all(&git)?;
        fs::copy(&head, git.join("HEAD"))?;
        fs::remove_file(&head)?;
    }
    Ok(repository)
}

pub(crate) fn copy_directory(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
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
