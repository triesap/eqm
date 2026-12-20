//! Actual v2 admission through object-first index publication.

use eqm_application::storage::sqlite::{
    CampaignHistoryError, CoordinateQuery, ImportDelivery, IndexPublicationError, RunState,
    SnapshotError, StoreEvidenceIndex, query_evidence, read_evidence_snapshot,
};
use eqm_application::{
    admit_evidence_bytes,
    storage::{
        InstallError, StoreLocation, initialize_store_roots, install_staged_evidence_object,
        stage_evidence_object,
    },
};
use eqm_domain::EvidenceKind;
use eqm_protocol::{EvidencePayloadV2Dto, WireUint, canonical_evidence_subject_v2};
use rusqlite::{Connection, params};
use std::error::Error;
use std::fs::{self, File};
use std::num::NonZeroUsize;
use std::os::unix::fs::symlink;
use std::path::Path;

fn index_path(root: &Path) -> std::path::PathBuf {
    root.join(".eqm/store/index/evidence.sqlite3")
}

fn remove_fixture_index(root: &Path) -> std::io::Result<()> {
    let index = index_path(root);
    for name in ["evidence.sqlite3-shm", "evidence.sqlite3-wal"] {
        let sidecar = index.with_file_name(name);
        if sidecar.try_exists()? {
            fs::remove_file(sidecar)?;
        }
    }
    fs::remove_file(index)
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
    assert_eq!(receipt.delivery(), ImportDelivery::NewAssertion);
    assert!(!receipt.attempt_conflicted());
    let reopened_store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let alternate = stage_input(&reopened_store, &input, other.raw_bytes())?;
    let alternate_installed = install_staged_evidence_object(&alternate)?;
    let receipt = writer.commit_original(&alternate_installed, &other)?;
    assert_eq!(receipt.raw(), other.raw_identity());
    assert_eq!(receipt.delivery(), ImportDelivery::AlternateOriginal);
    assert!(!receipt.attempt_conflicted());
    drop(writer);

    let replay_store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let replay_input = root.join("replayed-encodings");
    let mut replayed = Vec::new();
    for admission in [&first, &other] {
        let staged = stage_input(&replay_store, &replay_input, admission.raw_bytes())?;
        let installed = install_staged_evidence_object(&staged)?;
        assert!(
            !installed.created(),
            "replay must find the published original"
        );
        let mut writer = StoreEvidenceIndex::open(&replay_store)?;
        let result = writer.commit_original(&installed, admission)?;
        assert_eq!(result.raw(), admission.raw_identity());
        assert_eq!(result.semantic(), admission.semantic_identity());
        assert_eq!(result.delivery(), ImportDelivery::ExactReplay);
        assert!(!result.attempt_conflicted());
        replayed.push(installed);
    }
    assert_eq!(replayed[0].read_original()?.bytes(), first.raw_bytes());
    assert_eq!(replayed[1].read_original()?.bytes(), other.raw_bytes());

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
fn exact_replay_and_attempt_conflict_survive_reopen() -> Result<(), Box<dyn Error>> {
    let kind = EvidenceKind::Test;
    let fixture = super::kind_fixture(kind)?;
    let session = super::session_for(fixture.path())?;
    let (mut value, expected) = super::record_for_kind(&super::projections(&session)?, kind)?;
    let passed = super::seal(value.clone())?;
    let EvidencePayloadV2Dto::Test { execution } = &mut value.payload else {
        return Err("expected test execution".into());
    };
    execution.attempts[0].outcome = "failed".to_owned();
    execution.counts.passed = WireUint::new(0);
    execution.counts.failed = WireUint::new(1);
    let failed = super::seal(value)?;
    let lineage = super::lineage()?;
    let execution = super::execution()?;
    let first = admit_evidence_bytes(passed.raw_bytes(), &lineage, &execution, &expected)?;
    let conflict = admit_evidence_bytes(failed.raw_bytes(), &lineage, &execution, &expected)?;
    assert_ne!(first.semantic_identity(), conflict.semantic_identity());

    let root = fixture.path().canonicalize()?;
    let input = root.join("replayed-original");
    {
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let staged = stage_input(&store, &input, first.raw_bytes())?;
        let installed = install_staged_evidence_object(&staged)?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let result = writer.commit_original(&installed, &first)?;
        assert_eq!(result.delivery(), ImportDelivery::NewAssertion);
        assert!(!result.attempt_conflicted());
    }
    {
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        let staged = stage_input(&store, &input, first.raw_bytes())?;
        let installed = install_staged_evidence_object(&staged)?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let result = writer.commit_original(&installed, &first)?;
        assert_eq!(result.delivery(), ImportDelivery::ExactReplay);
        assert!(!result.attempt_conflicted());

        let staged = stage_input(&store, &input, conflict.raw_bytes())?;
        let installed = install_staged_evidence_object(&staged)?;
        let result = writer.commit_original(&installed, &conflict)?;
        assert_eq!(result.delivery(), ImportDelivery::NewAssertion);
        assert!(result.attempt_conflicted());
    }
    let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let staged = stage_input(&store, &input, first.raw_bytes())?;
    let installed = install_staged_evidence_object(&staged)?;
    let mut writer = StoreEvidenceIndex::open(&store)?;
    let result = writer.commit_original(&installed, &first)?;
    assert_eq!(result.delivery(), ImportDelivery::ExactReplay);
    assert!(result.attempt_conflicted());
    drop(writer);

    let reopened = Connection::open(index_path(&root))?;
    let totals: (i64, i64, i64) = reopened.query_row(
        "SELECT count(*), count(DISTINCT attempt_id), count(DISTINCT semantic_digest)
         FROM main.committed_evidence JOIN main.evidence_originals USING (raw_digest)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(totals, (2, 1, 2));
    Ok(())
}

#[test]
fn unresolvable_committed_reference_of_the_attempt_rejects_replay() -> Result<(), Box<dyn Error>> {
    let kind = EvidenceKind::Test;
    let fixture = super::kind_fixture(kind)?;
    let session = super::session_for(fixture.path())?;
    let (mut value, expected) = super::record_for_kind(&super::projections(&session)?, kind)?;
    let passed = super::seal(value.clone())?;
    let EvidencePayloadV2Dto::Test { execution } = &mut value.payload else {
        return Err("expected test execution".into());
    };
    execution.attempts[0].outcome = "failed".to_owned();
    execution.counts.passed = WireUint::new(0);
    execution.counts.failed = WireUint::new(1);
    let failed = super::seal(value)?;
    let lineage = super::lineage()?;
    let execution = super::execution()?;
    let first = admit_evidence_bytes(passed.raw_bytes(), &lineage, &execution, &expected)?;
    let conflict = admit_evidence_bytes(failed.raw_bytes(), &lineage, &execution, &expected)?;

    let root = fixture.path().canonicalize()?;
    let input = root.join("unresolvable-original");
    let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let mut first_installed = None;
    {
        let mut writer = StoreEvidenceIndex::open(&store)?;
        for admission in [&first, &conflict] {
            let staged = stage_input(&store, &input, admission.raw_bytes())?;
            let installed = install_staged_evidence_object(&staged)?;
            let result = writer.commit_original(&installed, admission)?;
            let is_first = admission.semantic_identity() == first.semantic_identity();
            assert_eq!(result.attempt_conflicted(), !is_first);
            if is_first {
                first_installed = Some(installed);
            }
        }
    }
    let first_installed = first_installed.ok_or("first original was not installed")?;

    // An external writer with foreign-key enforcement disabled removes the
    // mapping of the conflicting original, leaving a committed reference that
    // cannot be resolved to an exact original.
    let external = Connection::open(index_path(&root))?;
    external.pragma_update(None, "foreign_keys", false)?;
    let conflict_raw = conflict.raw_identity().as_digest().as_bytes().to_vec();
    let removed = external.execute(
        "DELETE FROM main.evidence_originals WHERE raw_digest = ?1",
        [&conflict_raw],
    )?;
    assert_eq!(removed, 1);
    drop(external);

    let mut writer = StoreEvidenceIndex::open(&store)?;
    assert_eq!(writer_reopen_counts(&root)?, (2, 1));
    assert!(matches!(
        writer.commit_original(&first_installed, &first),
        Err(IndexPublicationError::IncompleteReference)
    ));
    drop(writer);
    assert_eq!(writer_reopen_counts(&root)?, (2, 1));

    // Restore the conflicting mapping alone. With every reference resolvable
    // again, the replay is exact and still reports the recorded conflict.
    let conflict_semantic = conflict.semantic_identity().as_digest().as_bytes().to_vec();
    let external = Connection::open(index_path(&root))?;
    external.pragma_update(None, "foreign_keys", false)?;
    external.execute(
        "INSERT INTO main.evidence_originals (raw_digest, semantic_digest) VALUES (?1, ?2)",
        params![&conflict_raw, &conflict_semantic],
    )?;
    drop(external);

    let mut writer = StoreEvidenceIndex::open(&store)?;
    let result = writer.commit_original(&first_installed, &first)?;
    assert_eq!(result.delivery(), ImportDelivery::ExactReplay);
    assert!(result.attempt_conflicted());
    drop(writer);
    assert_eq!(writer_reopen_counts(&root)?, (2, 2));

    // Losing only the replayed original's own mapping must reject rather than
    // let the replay recreate the mapping and report exact delivery.
    let first_raw = first.raw_identity().as_digest().as_bytes().to_vec();
    let external = Connection::open(index_path(&root))?;
    external.pragma_update(None, "foreign_keys", false)?;
    let removed = external.execute(
        "DELETE FROM main.evidence_originals WHERE raw_digest = ?1",
        [&first_raw],
    )?;
    assert_eq!(removed, 1);
    drop(external);

    let mut writer = StoreEvidenceIndex::open(&store)?;
    assert!(matches!(
        writer.commit_original(&first_installed, &first),
        Err(IndexPublicationError::IncompleteReference)
    ));
    drop(writer);
    assert_eq!(writer_reopen_counts(&root)?, (2, 1));
    Ok(())
}

#[test]
fn committed_references_survive_campaign_supersession_and_selection() -> Result<(), Box<dyn Error>>
{
    use eqm_application::acquisition::{AcquisitionOutcome, AcquisitionReceipt};
    use eqm_domain::{CampaignId, PlanId, RunId, Sha256Digest};

    let kind = EvidenceKind::Test;
    let fixture = super::kind_fixture(kind)?;
    let session = super::session_for(fixture.path())?;
    let (value, expected) = super::record_for_kind(&super::projections(&session)?, kind)?;
    let admitted = super::seal(value)?;
    let lineage = super::lineage()?;
    let execution = super::execution()?;
    let first = admit_evidence_bytes(admitted.raw_bytes(), &lineage, &execution, &expected)?;
    let plan = PlanId::new("plan.release")?;
    let campaign = CampaignId::new("campaign.signup")?;
    let later = CampaignId::new("campaign.later")?;
    let run = RunId::new("run.one")?;
    let digest = Sha256Digest::hash_content(b"approved plan bytes");

    let root = fixture.path().canonicalize()?;
    let input = root.join("selection-original");
    let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let staged = stage_input(&store, &input, first.raw_bytes())?;
    let installed = install_staged_evidence_object(&staged)?;
    let mut writer = StoreEvidenceIndex::open(&store)?;
    writer.record_campaign_run(&plan, digest, &campaign, &run)?;
    let committed = writer.commit_original(&installed, &first)?;
    assert_eq!(committed.delivery(), ImportDelivery::NewAssertion);
    let receipt = |outcome| AcquisitionReceipt {
        plan_digest: digest,
        outcome,
    };
    writer.record_worker_receipt(&plan, &campaign, &run, &receipt(AcquisitionOutcome::Failed))?;
    writer.record_campaign_run(&plan, digest, &later, &run)?;
    writer.record_worker_receipt(&plan, &later, &run, &receipt(AcquisitionOutcome::Completed))?;
    writer.record_campaign_supersession(&plan, &campaign, &later)?;
    assert_eq!(writer.select_campaign(&plan, &later)?, None);
    assert!(matches!(
        writer.select_campaign(&plan, &campaign),
        Err(CampaignHistoryError::Superseded)
    ));
    drop(writer);

    let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let mut reopened = StoreEvidenceIndex::open(&store)?;
    assert_eq!(reopened.selected_campaign(&plan)?, Some(later.clone()));
    let history = reopened.campaign_history(&plan)?;
    assert_eq!(history.len(), 2);
    let position = |campaign: &CampaignId| {
        history
            .iter()
            .position(|record| record.campaign() == campaign)
            .ok_or("recorded campaign")
    };
    let superseded = position(&campaign)?;
    let selected = position(&later)?;
    assert!(history[superseded].superseded());
    assert!(history[superseded].is_complete());
    assert_eq!(
        history[superseded].runs()[0].state(),
        RunState::Terminal(AcquisitionOutcome::Failed)
    );
    assert!(!history[selected].superseded());
    assert!(history[selected].is_complete());
    let replayed = reopened.commit_original(&installed, &first)?;
    assert_eq!(replayed.delivery(), ImportDelivery::ExactReplay);
    drop(reopened);

    let index = Connection::open(index_path(&root))?;
    let retained: (i64, i64, i64, i64) = index.query_row(
        "SELECT (SELECT count(*) FROM main.committed_evidence),
                (SELECT count(*) FROM main.execution_attempts WHERE campaign = ?1),
                (SELECT count(*) FROM main.campaign_supersessions),
                (SELECT count(*) FROM main.worker_receipts)",
        [campaign.as_str()],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    assert_eq!(retained, (1, 1, 1, 2));
    assert_eq!(installed.read_original()?.bytes(), first.raw_bytes());
    Ok(())
}

fn writer_reopen_counts(root: &Path) -> Result<(i64, i64), Box<dyn Error>> {
    let connection = Connection::open(index_path(root))?;
    let counts = connection.query_row(
        "SELECT (SELECT count(*) FROM main.committed_evidence),
         (SELECT count(*) FROM main.evidence_originals)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(counts)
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

#[test]
fn published_originals_form_consistent_snapshot_generations() -> Result<(), Box<dyn Error>> {
    let kind = EvidenceKind::Test;
    let fixture = super::kind_fixture(kind)?;
    let session = super::session_for(fixture.path())?;
    let (value, expected) = super::record_for_kind(&super::projections(&session)?, kind)?;
    let compact = super::seal(value)?;
    let lineage = super::lineage()?;
    let execution = super::execution()?;
    let admission = admit_evidence_bytes(compact.raw_bytes(), &lineage, &execution, &expected)?;
    let root = fixture.path().canonicalize()?;
    let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let input = root.join("storage-original");
    let staged = stage_input(&store, &input, admission.raw_bytes())?;
    let installed = install_staged_evidence_object(&staged)?;
    let mut writer = StoreEvidenceIndex::open(&store)?;
    let before = read_evidence_snapshot(&mut writer, 16)?;
    assert!(before.references().is_empty());
    writer.commit_original(&installed, &admission)?;
    let published = read_evidence_snapshot(&mut writer, 16)?;
    assert_ne!(published.generation(), before.generation());
    assert_eq!(published.references().len(), 1);
    let reference = &published.references()[0];
    assert_eq!(reference.raw(), admission.raw_identity());
    assert_eq!(
        reference.semantic().as_bytes(),
        admission.semantic_identity().as_digest().as_bytes()
    );
    assert_eq!(
        published
            .load(&store, reference, reference.byte_length())?
            .bytes(),
        admission.raw_bytes()
    );
    // Publication records the result's typed specification and selected
    // policy, and the indexed query finds the reference by them without an
    // original read.
    let subject = canonical_evidence_subject_v2(admission.result().subject())?;
    let coordinates = CoordinateQuery {
        subject: Some(&subject),
        specification: Some(admission.evidence_spec_digest().as_digest()),
        policy: Some(admission.policy_digest().as_digest()),
        ..Default::default()
    };
    let found = query_evidence(&mut writer, &coordinates)?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].raw(), admission.raw_identity().as_digest());
    assert_eq!(found[0].specification(), coordinates.specification);
    assert_eq!(found[0].policy(), coordinates.policy);
    assert!(!found[0].conflicted());
    let by_policy = query_evidence(
        &mut writer,
        &CoordinateQuery {
            policy: coordinates.policy,
            ..Default::default()
        },
    )?;
    assert_eq!(by_policy, found);
    let installed_path = root
        .join(".eqm/store/objects")
        .join(installed.digest().to_string());
    let parked = root.join("parked-original");
    fs::rename(&installed_path, &parked)?;
    assert!(matches!(
        read_evidence_snapshot(&mut writer, 16),
        Err(SnapshotError::Object(InstallError::UnsafeEntry))
    ));
    fs::rename(&parked, &installed_path)?;
    assert_eq!(read_evidence_snapshot(&mut writer, 16)?, published);
    assert!(matches!(
        read_evidence_snapshot(&mut writer, 0),
        Err(SnapshotError::TooManyReferences)
    ));
    Ok(())
}

#[test]
fn retained_recovery_point_rebuilds_a_deleted_fixture_index() -> Result<(), Box<dyn Error>> {
    use eqm_application::acquisition::{AcquisitionOutcome, AcquisitionReceipt};
    use eqm_application::storage::sqlite::{
        CheckpointMode, IndexRebuildError, IndexRebuildLimits, VerificationReceiptExpectation,
    };
    use eqm_domain::{
        CampaignId, ObligationDigest, PlanId, RawObjectDigest, RunId, Sha256Digest,
        TrustConfigurationDigest,
    };
    use eqm_engine::{VerificationBinding, VerificationObject};

    let fixture = super::kind_fixture(EvidenceKind::Test)?;
    let session = super::session_for(fixture.path())?;
    let (mut value, expected) =
        super::record_for_kind(&super::projections(&session)?, EvidenceKind::Test)?;
    let passed = super::seal(value.clone())?;
    let EvidencePayloadV2Dto::Test { execution } = &mut value.payload else {
        return Err("expected test execution".into());
    };
    execution.attempts[0].outcome = "failed".to_owned();
    execution.counts.passed = WireUint::new(0);
    execution.counts.failed = WireUint::new(1);
    let failed = super::seal(value)?;
    let lineage = super::lineage()?;
    let execution = super::execution()?;
    let first = admit_evidence_bytes(passed.raw_bytes(), &lineage, &execution, &expected)?;
    let second = admit_evidence_bytes(failed.raw_bytes(), &lineage, &execution, &expected)?;

    let root = fixture.path().canonicalize()?;
    let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let plan = PlanId::new("plan.release")?;
    let campaign = CampaignId::new("campaign.signup")?;
    let replacement = CampaignId::new("campaign.replacement")?;
    let run = RunId::new("run.one")?;
    let plan_digest = Sha256Digest::hash_content(b"approved plan fixture");
    let trust_context = VerificationBinding {
        object: VerificationObject::Evidence(first.semantic_identity()),
        obligation: ObligationDigest::hash_content(b"required review fixture"),
        subject: first.result().subject().clone(),
        grouped_subjects: None,
        trust_configuration: TrustConfigurationDigest::hash_content(b"trust fixture"),
        evaluated_at: "2026-01-01T00:00:00Z".parse()?,
    };
    let receipt_expected = VerificationReceiptExpectation {
        binding: &trust_context,
        verifier: Sha256Digest::hash_content(b"verifier fixture"),
    };
    let receipt_bytes = br#"{"verified":true,"effective_trust":"signed_ci"}"#;
    let material_bytes = b"original verification material";
    let receipt_digest = RawObjectDigest::hash_content(receipt_bytes);
    let material_digest = RawObjectDigest::hash_content(material_bytes).as_digest();
    let archive = Sha256Digest::hash_content(b"recorded decision archive");
    let fixture_limit = NonZeroUsize::new(200_000).ok_or("fixture limits")?;
    let limits = IndexRebuildLimits {
        rows: fixture_limit,
        manifest_bytes: fixture_limit,
        original_bytes: fixture_limit,
        directory_entries: fixture_limit,
    };
    let subject = canonical_evidence_subject_v2(first.result().subject())?;
    let query = CoordinateQuery {
        subject: Some(&subject),
        ..Default::default()
    };

    let mut writer = StoreEvidenceIndex::open(&store)?;
    for original in [&first, &second] {
        let staged = stage_input(&store, &root.join("assertion"), original.raw_bytes())?;
        let installed = install_staged_evidence_object(&staged)?;
        writer.commit_original(&installed, original)?;
    }
    for (recorded_campaign, outcome) in [
        (&campaign, AcquisitionOutcome::Failed),
        (&replacement, AcquisitionOutcome::Completed),
    ] {
        writer.record_campaign_run(&plan, plan_digest, recorded_campaign, &run)?;
        writer.record_worker_receipt(
            &plan,
            recorded_campaign,
            &run,
            &AcquisitionReceipt {
                plan_digest,
                outcome,
            },
        )?;
    }
    writer.record_campaign_supersession(&plan, &campaign, &replacement)?;
    writer.select_campaign(&plan, &replacement)?;
    {
        let receipt = stage_input(&store, &root.join("receipt"), receipt_bytes)?;
        let material = stage_input(&store, &root.join("material"), material_bytes)?;
        let receipt = install_staged_evidence_object(&receipt)?;
        let material = install_staged_evidence_object(&material)?;
        assert!(writer.commit_verification_receipt(&receipt, &receipt_expected, &[&material])?);
        assert!(writer.retain_archive_original(archive, &material)?);
    }
    let before = query_evidence(&mut writer, &query)?;
    assert_eq!(before.len(), 2);
    assert!(before.iter().all(|record| record.conflicted()));
    let history = writer.campaign_history(&plan)?;
    let complete_manifest = writer.capture_rebuild_manifest(limits)?;
    assert!(writer.checkpoint(CheckpointMode::Truncate)?.complete());
    drop(writer);

    // An additive upgrade from v4 leaves earlier evidence without these coordinates.
    let index = index_path(&root);
    let connection = Connection::open(&index)?;
    assert_eq!(
        connection.execute(
            "DELETE FROM main.evidence_coordinates WHERE raw_digest = ?1",
            [first.raw_identity().as_digest().as_bytes()]
        )?,
        1
    );
    drop(connection);
    let mut writer = StoreEvidenceIndex::open(&store)?;
    let incomplete = query_evidence(&mut writer, &query)?;
    assert!(
        incomplete
            .iter()
            .any(|record| record.specification().is_none())
    );
    let manifest = writer.capture_rebuild_manifest(limits)?;
    assert_ne!(manifest.digest(), complete_manifest.digest());
    let durable_fixture = root.join("retained-manifest");
    fs::write(&durable_fixture, manifest.bytes())?;
    assert!(writer.checkpoint(CheckpointMode::Truncate)?.complete());
    drop(writer);

    remove_fixture_index(&root)?;

    let bytes = fs::read(durable_fixture)?;
    let mut writer = StoreEvidenceIndex::open(&store)?;
    assert!(query_evidence(&mut writer, &query)?.is_empty());
    assert!(matches!(
        writer.rebuild_from_manifest(&bytes, receipt_digest, limits),
        Err(IndexRebuildError::ManifestDigest)
    ));
    let mut extra = bytes.clone();
    extra.push(0);
    assert!(matches!(
        writer.rebuild_from_manifest(&extra, RawObjectDigest::hash_content(&extra), limits),
        Err(IndexRebuildError::InvalidManifest)
    ));
    let one_byte = IndexRebuildLimits {
        original_bytes: NonZeroUsize::MIN,
        ..limits
    };
    assert!(matches!(
        writer.rebuild_from_manifest(&bytes, manifest.digest(), one_byte),
        Err(IndexRebuildError::LimitExceeded)
    ));

    // The final archive row must resolve even when every prior insert works.
    let mut invalid_reference = bytes.clone();
    let archive_row = [
        &32_u32.to_be_bytes()[..],
        archive.as_bytes(),
        &32_u32.to_be_bytes()[..],
        material_digest.as_bytes(),
    ]
    .concat();
    let mut matches = bytes
        .windows(archive_row.len())
        .enumerate()
        .filter(|(_, row)| *row == archive_row);
    let (offset, _) = matches.next().ok_or("encoded archive row")?;
    assert!(matches.next().is_none());
    let archive_raw_offset = offset + archive_row.len() - 32;
    let archive_raw = &mut invalid_reference[archive_raw_offset..][..32];
    assert_eq!(archive_raw, material_digest.as_bytes());
    archive_raw.fill(0);
    assert!(matches!(
        writer.rebuild_from_manifest(
            &invalid_reference,
            RawObjectDigest::hash_content(&invalid_reference),
            limits
        ),
        Err(IndexRebuildError::Index(_))
    ));
    assert!(query_evidence(&mut writer, &query)?.is_empty());
    assert!(matches!(
        writer.campaign_history(&plan),
        Err(CampaignHistoryError::UnknownPlan)
    ));

    let retained_material = root
        .join(".eqm/store/objects")
        .join(material_digest.to_string());
    let parked = root.join("parked-material");
    fs::rename(&retained_material, &parked)?;
    assert!(
        matches!(writer.rebuild_from_manifest(&bytes, manifest.digest(), limits), Err(IndexRebuildError::Original { digest, .. }) if digest == material_digest)
    );
    assert!(query_evidence(&mut writer, &query)?.is_empty());
    assert!(matches!(
        writer.campaign_history(&plan),
        Err(CampaignHistoryError::UnknownPlan)
    ));
    fs::rename(parked, &retained_material)?;

    writer.rebuild_from_manifest(&bytes, manifest.digest(), limits)?;
    assert_eq!(writer.capture_rebuild_manifest(limits)?, complete_manifest);
    assert_eq!(query_evidence(&mut writer, &query)?, before);
    assert_eq!(writer.campaign_history(&plan)?, history);
    assert_eq!(writer.selected_campaign(&plan)?, Some(replacement));
    assert!(writer.is_archive_protected(material_digest)?);
    let receipt =
        writer.read_verification_receipt(receipt_digest, &receipt_expected, fixture_limit)?;
    assert_eq!(receipt.receipt().bytes(), receipt_bytes);
    assert_eq!(receipt.material(), &[material_digest]);
    assert_eq!(
        writer
            .read_verification_material(
                material_digest,
                receipt_digest,
                &receipt_expected,
                fixture_limit
            )?
            .bytes(),
        material_bytes
    );
    assert_eq!(fs::read(retained_material)?, material_bytes);
    assert!(matches!(
        writer.rebuild_from_manifest(&bytes, manifest.digest(), limits),
        Err(IndexRebuildError::DestinationNotEmpty)
    ));
    Ok(())
}

#[test]
fn v5_evidence_coordinates_match_after_migration_and_restore() -> Result<(), Box<dyn Error>> {
    use eqm_application::storage::sqlite::{
        CheckpointMode, IndexRebuildLimits, prepare_index_migration,
    };

    let fixture = super::kind_fixture(EvidenceKind::Test)?;
    let session = super::session_for(fixture.path())?;
    let (value, expected) =
        super::record_for_kind(&super::projections(&session)?, EvidenceKind::Test)?;
    let sealed = super::seal(value)?;
    let admitted = admit_evidence_bytes(
        sealed.raw_bytes(),
        &super::lineage()?,
        &super::execution()?,
        &expected,
    )?;
    let root = fixture.path().canonicalize()?;
    let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
    let mut writer = StoreEvidenceIndex::open(&store)?;
    {
        let staged = stage_input(&store, &root.join("assertion"), admitted.raw_bytes())?;
        let installed = install_staged_evidence_object(&staged)?;
        writer.commit_original(&installed, &admitted)?;
    }
    let coordinates = CoordinateQuery {
        specification: Some(admitted.evidence_spec_digest().as_digest()),
        policy: Some(admitted.policy_digest().as_digest()),
        ..Default::default()
    };
    let exact_reference = query_evidence(&mut writer, &coordinates)?;
    assert_eq!(exact_reference.len(), 1);
    assert_eq!(
        exact_reference[0].raw(),
        admitted.raw_identity().as_digest()
    );
    drop(writer);
    let fixture_database = Connection::open(index_path(&root))?;
    fixture_database.execute_batch(
        "BEGIN IMMEDIATE;
         DROP TABLE main.decision_archives;
         DROP TABLE main.acquisition_terminals;
         DROP TABLE main.acquisition_publications;
         DROP TABLE main.acquisition_invocations;
         DROP TABLE main.storage_leases;
         DROP TABLE main.archive_originals;
         PRAGMA main.user_version = 5;
         COMMIT;",
    )?;
    drop(fixture_database);

    let bound = NonZeroUsize::new(200_000).ok_or("fixture limit")?;
    let limits = IndexRebuildLimits {
        rows: bound,
        original_bytes: bound,
        manifest_bytes: bound,
        directory_entries: bound,
    };
    let prepared = prepare_index_migration(&store, 5, limits)?;
    let recovery = prepared.recovery_point().clone();
    prepared.commit(recovery.digest())?;
    let mut migrated = StoreEvidenceIndex::open(&store)?;
    assert_eq!(
        query_evidence(&mut migrated, &coordinates)?,
        exact_reference
    );
    assert_eq!(migrated.capture_rebuild_manifest(limits)?, recovery);
    assert!(migrated.checkpoint(CheckpointMode::Truncate)?.complete());
    drop(migrated);

    remove_fixture_index(&root)?;
    let mut restored = StoreEvidenceIndex::open(&store)?;
    restored.rebuild_from_manifest(recovery.bytes(), recovery.digest(), limits)?;
    assert_eq!(
        query_evidence(&mut restored, &coordinates)?,
        exact_reference
    );
    assert_eq!(restored.capture_rebuild_manifest(limits)?, recovery);
    Ok(())
}
