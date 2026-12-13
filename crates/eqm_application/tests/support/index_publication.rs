//! Actual v2 admission through object-first index publication.

use eqm_application::storage::sqlite::{IndexPublicationError, StoreEvidenceIndex};
use eqm_application::{
    admit_evidence_bytes,
    storage::{
        InstallError, StoreLocation, initialize_store_roots, install_staged_evidence_object,
        stage_evidence_object,
    },
};
use eqm_domain::EvidenceKind;
use rusqlite::Connection;
use std::error::Error;
use std::fs::{self, File};
use std::num::NonZeroUsize;
use std::os::unix::fs::symlink;
use std::path::Path;

fn index_path(root: &Path) -> std::path::PathBuf {
    root.join(".eqm/store/index/evidence.sqlite3")
}

fn stage_input<'a>(
    store: &'a eqm_application::storage::StoreRoots,
    input: &Path,
    bytes: &[u8],
) -> Result<eqm_application::storage::StagedEvidenceObject<'a>, Box<dyn Error>> {
    fs::write(input, bytes)?;
    let limit = NonZeroUsize::new(bytes.len()).ok_or("fixture original size")?;
    Ok(stage_evidence_object(store, &File::open(input)?, limit)?)
}

#[test]
fn committed_index_exposes_only_matching_installed_originals_in_its_store()
-> Result<(), Box<dyn Error>> {
    let kind = EvidenceKind::Test;
    let fixture = super::kind_fixture(kind)?;
    let session = super::session_for(fixture.path())?;
    let (value, expected) = super::record_for_kind(&super::projections(&session)?, kind)?;
    let compact = super::seal(value)?;
    let pretty = serde_json::to_vec_pretty(compact.record())?;
    let lineage = super::lineage()?;
    let execution = super::execution()?;
    let first = admit_evidence_bytes(compact.raw_bytes(), &lineage, &execution, &expected)?;
    let other = admit_evidence_bytes(&pretty, &lineage, &execution, &expected)?;
    assert_eq!(first.semantic_identity(), other.semantic_identity());
    assert_ne!(first.raw_identity(), other.raw_identity());

    let root = fixture.path().canonicalize()?;
    let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let input = root.join("storage-original");
    let staged = stage_input(&store, &input, first.raw_bytes())?;
    let installed = install_staged_evidence_object(&staged)?;
    let mut writer = StoreEvidenceIndex::open(&store)?;
    assert!(matches!(
        writer.commit_original(&installed, &other),
        Err(IndexPublicationError::ForeignOriginal)
    ));
    let foreign_directory = tempfile::tempdir()?;
    let foreign_root = foreign_directory.path().canonicalize()?;
    let foreign = initialize_store_roots(StoreLocation::Development {
        repository: &foreign_root,
    })?;
    let foreign_staged = stage_input(&foreign, &foreign_root.join("input"), first.raw_bytes())?;
    let foreign_installed = install_staged_evidence_object(&foreign_staged)?;
    assert!(matches!(
        writer.commit_original(&foreign_installed, &first),
        Err(IndexPublicationError::ForeignStore)
    ));
    let installed_path = root
        .join(".eqm/store/objects")
        .join(installed.digest().to_string());
    let parked = root.join("parked-original");
    fs::rename(&installed_path, &parked)?;
    assert!(matches!(
        writer.commit_original(&installed, &first),
        Err(IndexPublicationError::Object(InstallError::UnsafeEntry))
    ));
    fs::rename(&parked, &installed_path)?;
    let read_index = Connection::open(index_path(&root))?;
    let count: i64 =
        read_index.query_row("SELECT count(*) FROM main.committed_evidence", [], |row| {
            row.get(0)
        })?;
    assert_eq!(count, 0);
    drop(read_index);

    let receipt = writer.commit_original(&installed, &first)?;
    assert_eq!(receipt.raw(), first.raw_identity());
    assert_eq!(receipt.semantic(), first.semantic_identity());
    let reopened_store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let alternate = stage_input(&reopened_store, &input, other.raw_bytes())?;
    let alternate_installed = install_staged_evidence_object(&alternate)?;
    let receipt = writer.commit_original(&alternate_installed, &other)?;
    assert_eq!(receipt.raw(), other.raw_identity());
    drop(writer);

    let reopened = Connection::open(index_path(&root))?;
    let totals: (i64, i64, i64) = reopened.query_row(
        "SELECT count(*), count(DISTINCT attempt_id), count(DISTINCT semantic_digest)
         FROM main.committed_evidence JOIN main.evidence_originals USING (raw_digest)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(totals, (2, 1, 1));
    assert_eq!(installed.read_original()?.bytes(), first.raw_bytes());
    assert_eq!(
        alternate_installed.read_original()?.bytes(),
        other.raw_bytes()
    );
    Ok(())
}

#[test]
fn sqlite_open_rejects_an_unsafe_sidecar_before_creating_metadata() -> Result<(), Box<dyn Error>> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path().canonicalize()?;
    let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let original = root.join("untouched");
    fs::write(&original, b"unrelated bytes")?;
    let index = index_path(&root);
    let sidecar = index.with_file_name("evidence.sqlite3-journal");
    symlink(&original, &sidecar)?;
    assert!(matches!(
        StoreEvidenceIndex::open(&store),
        Err(IndexPublicationError::UnsafeDatabase)
    ));
    assert!(!index.exists());
    assert_eq!(fs::read(original)?, b"unrelated bytes");
    assert!(fs::symlink_metadata(sidecar)?.is_symlink());
    Ok(())
}
