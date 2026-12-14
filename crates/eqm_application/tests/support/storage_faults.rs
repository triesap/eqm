//! Process-exit faults against the actual native publication and WAL paths.

use eqm_application::admit_evidence_bytes;
use eqm_application::storage::sqlite::{
    CheckpointMode, LeasePolicy, ReclamationOutcome, ReclamationRequest, ReclamationTarget,
    RecoveryArea, RecoveryObservation, RetentionClass, RetentionPolicy, RetentionRule,
    SnapshotError, StoreEvidenceIndex, inspect_interrupted_publication, read_evidence_snapshot,
};
use eqm_application::storage::{
    InstallError, StoreLocation, initialize_store_roots, install_staged_evidence_object,
    stage_evidence_object,
};
use eqm_domain::{EvidenceKind, MAX_RAW_EVIDENCE_BYTES, RawObjectDigest, Sha256Digest};
use eqm_protocol::AdmittedEvidenceV2;
use rusqlite::Connection;
use std::error::Error;
use std::fs::{self, File, Permissions};
use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const CASES: &[&str] = &[
    "staged",
    "installed",
    "uncommitted",
    "checkpoint-blocked",
    "checkpoint-complete",
    "reclaimed",
];
const EXIT_AT_BOUNDARY: i32 = 73;
const CHILD_ROOT: &str = "EQM_STORAGE_FAULT_FIXTURE";
const CHILD_CASE: &str = "EQM_STORAGE_FAULT_BOUNDARY";
const FIXTURE_PREFIX: &str = "eqm-storage-fault-";
const LIMIT: NonZeroUsize = NonZeroUsize::MIN.saturating_add(65_535);

fn admission(root: &Path) -> Result<AdmittedEvidenceV2, Box<dyn Error>> {
    let session = super::session_for(root)?;
    let (value, expected) =
        super::record_for_kind(&super::projections(&session)?, EvidenceKind::Test)?;
    let sealed = super::seal(value)?;
    Ok(admit_evidence_bytes(
        sealed.raw_bytes(),
        &super::lineage()?,
        &super::execution()?,
        &expected,
    )?)
}

fn object_path(root: &Path, raw: Sha256Digest) -> PathBuf {
    root.join(".eqm/store/objects").join(raw.to_string())
}

fn exit_at_boundary() -> ! {
    // Exit immediately so Rust transaction, handle, and staging destructors cannot tidy the state.
    std::process::exit(EXIT_AT_BOUNDARY)
}

fn child(root: &Path, case: &str) -> Result<(), Box<dyn Error>> {
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR")).canonicalize()?;
    if root.parent() != Some(scratch.as_path())
        || !root
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(FIXTURE_PREFIX))
        || !CASES.contains(&case)
    {
        return Err("storage fault child requires an isolated fixture and known boundary".into());
    }
    let evidence = admission(root)?;
    let store = initialize_store_roots(StoreLocation::Development { repository: root })?;
    let input = root.join("fixture-original");
    fs::write(&input, evidence.raw_bytes())?;
    let mut owner = StoreEvidenceIndex::open(&store)?;
    let staged = stage_evidence_object(&store, &File::open(&input)?, LIMIT)?;
    if case == "staged" {
        exit_at_boundary();
    }
    let installed = install_staged_evidence_object(&staged)?;
    if case == "installed" {
        exit_at_boundary();
    }
    let index = root.join(".eqm/store/index/evidence.sqlite3");
    if case == "uncommitted" {
        let transaction = Connection::open(index)?;
        transaction.execute_batch("BEGIN IMMEDIATE; INSERT INTO main.acquisition_plans VALUES ('fault.plan', zeroblob(32));")?;
        exit_at_boundary();
    }
    if case == "checkpoint-blocked" {
        let reader = Connection::open(index)?;
        reader.execute_batch("BEGIN")?;
        let seen: i64 =
            reader.query_row("SELECT count(*) FROM main.committed_evidence", [], |row| {
                row.get(0)
            })?;
        assert_eq!(seen, 0);
        owner.commit_original(&installed, &evidence)?;
        assert!(!owner.checkpoint(CheckpointMode::Passive)?.complete());
        exit_at_boundary();
    }
    owner.commit_original(&installed, &evidence)?;
    if case == "checkpoint-complete" {
        assert!(owner.checkpoint(CheckpointMode::Truncate)?.complete());
        exit_at_boundary();
    }

    // A separate unreachable original can be reclaimed while the evidence remains indexed.
    const ORPHAN: &[u8] = b"unreachable fixture original";
    let orphan_input = root.join("fixture-orphan");
    fs::write(&orphan_input, ORPHAN)?;
    let orphan = stage_evidence_object(&store, &File::open(orphan_input)?, LIMIT)?;
    let orphan_original = install_staged_evidence_object(&orphan)?;
    let orphan_digest = orphan_original.digest().as_digest();
    drop(orphan_original);
    drop(orphan);
    drop(installed);
    drop(staged);
    let preserve = RetentionRule::Preserve;
    let request = ReclamationRequest {
        target: ReclamationTarget::Original(orphan_digest),
        class: RetentionClass::Log,
        retention: RetentionPolicy {
            temporary_work: preserve,
            release_evidence: preserve,
            signed_original: preserve,
            verification_material: preserve,
            log: RetentionRule::ReclaimAfter(Duration::ZERO),
            attachment: preserve,
        },
        leases: LeasePolicy::new(LIMIT, Duration::from_secs(30))?,
        now: "9999-01-01T00:00:00Z".parse()?,
        max_entries: LIMIT,
        max_original_bytes: LIMIT,
    };
    assert!(matches!(
        owner.reclaim_eligible_artifact(&request)?,
        ReclamationOutcome::Reclaimed { .. }
    ));
    exit_at_boundary();
}

#[test]
fn native_storage_boundaries_reopen_after_process_exit() -> Result<(), Box<dyn Error>> {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = PathBuf::from(root).canonicalize()?;
        return child(&root, &std::env::var(CHILD_CASE)?);
    }
    let prepared = super::kind_fixture(EvidenceKind::Test)?;
    for case in CASES {
        let fixture = tempfile::Builder::new()
            .prefix(FIXTURE_PREFIX)
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
        let root = fixture.path().canonicalize()?;
        super::copy_directory(prepared.path(), &root)?;
        let evidence = admission(&root)?;
        let output = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "storage_faults::native_storage_boundaries_reopen_after_process_exit",
                "--nocapture",
            ])
            .env(CHILD_ROOT, &root)
            .env(CHILD_CASE, case)
            .output()?;
        assert_eq!(
            output.status.code(),
            Some(EXIT_AT_BOUNDARY),
            "{case}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let mut owner = StoreEvidenceIndex::open(&store)?;
        let snapshot = read_evidence_snapshot(&mut owner, 2)?;
        let raw = evidence.raw_identity().as_digest();
        let observations = inspect_interrupted_publication(&mut owner, LIMIT, LIMIT)?;
        match *case {
            "staged" => {
                assert!(snapshot.references().is_empty());
                assert!(!object_path(&root, raw).exists());
                assert!(observations.iter().any(|item| matches!(
                    item,
                    RecoveryObservation::Staged {
                        area: RecoveryArea::Staging,
                        ..
                    }
                )));
            }
            "installed" | "uncommitted" => {
                assert!(snapshot.references().is_empty());
                assert_eq!(fs::read(object_path(&root, raw))?, evidence.raw_bytes());
                assert!(observations.iter().any(|item| matches!(item, RecoveryObservation::OrphanCandidate(digest) if *digest == raw)));
                let db = Connection::open(root.join(".eqm/store/index/evidence.sqlite3"))?;
                let pending: i64 = db.query_row(
                    "SELECT count(*) FROM main.acquisition_plans WHERE plan = 'fault.plan'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(pending, 0);
            }
            _ => {
                assert_eq!(snapshot.references().len(), 1);
                assert_eq!(snapshot.references()[0].raw(), evidence.raw_identity());
                assert_eq!(fs::read(object_path(&root, raw))?, evidence.raw_bytes());
                assert!(observations.iter().any(
                    |item| matches!(item, RecoveryObservation::Committed(digest) if *digest == raw)
                ));
                if *case == "reclaimed" {
                    let orphan =
                        RawObjectDigest::hash_content(b"unreachable fixture original").as_digest();
                    assert!(!object_path(&root, orphan).exists());
                    let expected_suffix = format!("-{orphan}");
                    let marker = observations
                        .iter()
                        .find_map(|item| match item {
                            RecoveryObservation::Unknown {
                                area: RecoveryArea::Staging,
                                name,
                            } if name.to_str().is_some_and(|value| {
                                value.starts_with("reclaim-") && value.ends_with(&expected_suffix)
                            }) =>
                            {
                                Some(name)
                            }
                            _ => None,
                        })
                        .ok_or("the exact reclaimed payload must leave a private marker")?;
                    let state = fs::symlink_metadata(root.join(".eqm/store/staging").join(marker))?;
                    assert!(state.is_file());
                    assert_eq!(state.len(), 0);
                }
                assert!(owner.checkpoint(CheckpointMode::Truncate)?.complete());
            }
        }
        if *case == "checkpoint-complete" {
            let path = object_path(&root, raw);
            let saved = root.join("retained-fixture-original");
            fs::rename(&path, &saved)?;
            let oversized = File::create_new(&path)?;
            oversized.set_len(u64::try_from(MAX_RAW_EVIDENCE_BYTES)? + 1)?;
            fs::set_permissions(&path, Permissions::from_mode(0o400))?;
            drop(oversized);
            assert!(matches!(
                read_evidence_snapshot(&mut owner, 2),
                Err(SnapshotError::Object(InstallError::ExistingTooLarge))
            ));
            assert!(inspect_interrupted_publication(&mut owner, LIMIT, LIMIT)?.iter().any(|item| matches!(item, RecoveryObservation::InvalidCommitted { digest, error: InstallError::ExistingTooLarge } if *digest == raw)));
            assert_eq!(fs::read(saved)?, evidence.raw_bytes());
        }
    }
    Ok(())
}
