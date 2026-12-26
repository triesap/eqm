//! Native journal contention and fixture storage observations.

use super::{ApprovedSelection, RuntimeFixture, duration_micros, sample};
use eqm_application::PolicySelectionRequest;
use eqm_application::acquisition::{AcquisitionRunKey, AcquisitionTerminal};
use eqm_application::session::PreparedSession;
use eqm_application::storage::sqlite::{IndexPublicationError, StoreEvidenceIndex};
use eqm_application::storage::{StoreLocation, initialize_store_roots};
use eqm_domain::{CampaignId, RunId};
use eqm_manifest::confined::MAX_INGRESS_ENTRIES;
use serde_json::{Value, json};
use std::error::Error;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Instant;

const RUNS_PER_SAMPLE: usize = 12;

pub(super) fn store_bytes(repository: &Path) -> Result<u64, Box<dyn Error>> {
    let generated = repository.join(".eqm");
    let mut remaining = MAX_INGRESS_ENTRIES;
    match fs::symlink_metadata(&generated) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
        Ok(metadata) if metadata.is_dir() => fixture_tree_bytes(&generated, &mut remaining),
        Ok(_) => Err("benchmark fixture output root is not a directory".into()),
    }
}

fn fixture_tree_bytes(path: &Path, remaining: &mut usize) -> Result<u64, Box<dyn Error>> {
    let mut bytes = 0_u64;
    for entry in fs::read_dir(path)? {
        *remaining = remaining
            .checked_sub(1)
            .ok_or("benchmark store entry limit")?;
        let entry = entry?;
        let kind = entry.file_type()?;
        let size = if kind.is_dir() {
            fixture_tree_bytes(&entry.path(), remaining)?
        } else if kind.is_file() {
            entry.metadata()?.len()
        } else {
            return Err("benchmark store contains a non-regular fixture entry".into());
        };
        bytes = bytes
            .checked_add(size)
            .ok_or("benchmark store size overflow")?;
    }
    Ok(bytes)
}

pub(super) fn contended_capture(
    workspace: &PreparedSession,
    selections: &[PolicySelectionRequest],
    runtime: &[RuntimeFixture],
    approved: &ApprovedSelection,
    reference: &Value,
    iteration: usize,
) -> Result<Value, Box<dyn Error>> {
    let store = initialize_store_roots(StoreLocation::Development {
        repository: workspace.repository_root(),
    })?;
    let mut index = StoreEvidenceIndex::open(&store)?;
    let blocked_at = Instant::now();
    let blocked = sample(workspace, selections, runtime);
    let busy_us = duration_micros(blocked_at.elapsed())?;
    match blocked {
        Err(error)
            if matches!(
                error.downcast_ref::<IndexPublicationError>(),
                Some(IndexPublicationError::InitializationBusy)
            ) => {}
        Err(error) => return Err(error),
        Ok(_) => return Err("benchmark reader bypassed the active writer's ownership".into()),
    }
    let journal_at = Instant::now();
    record_skipped_runs(&mut index, approved, iteration)?;
    let journal_us = duration_micros(journal_at.elapsed())?;
    drop(index);
    let recovered_at = Instant::now();
    let capture = sample(workspace, selections, runtime)?;
    let recovered_capture_us = duration_micros(recovered_at.elapsed())?;
    if &capture.identity != reference {
        return Err("acquisition bookkeeping changed the recovered benchmark decision".into());
    }
    Ok(json!({
        "read_busy_us": busy_us,
        "journal_us": journal_us,
        "recovered_capture_us": recovered_capture_us,
        "journal_events": RUNS_PER_SAMPLE * 2,
    }))
}

fn record_skipped_runs(
    index: &mut StoreEvidenceIndex<'_>,
    approved: &ApprovedSelection,
    iteration: usize,
) -> Result<(), Box<dyn Error>> {
    let campaign = CampaignId::new(format!("benchmark.contention.sample{iteration}"))?;
    let runs = (0..RUNS_PER_SAMPLE)
        .map(|index| RunId::new(format!("benchmark.run{index}")))
        .collect::<Result<Vec<_>, _>>()?;
    let keys = runs.iter().map(|run| AcquisitionRunKey {
        plan: &approved.plan,
        plan_digest: approved.digest,
        campaign: &campaign,
        run,
    });
    // Register the whole admitted campaign before closing any of its runs.
    for key in keys.clone() {
        index.record_acquisition_start(&key, &approved.name, &approved.cases)?;
    }
    for key in keys {
        index.record_acquisition_terminal(&key, AcquisitionTerminal::Skipped)?;
    }
    Ok(())
}
