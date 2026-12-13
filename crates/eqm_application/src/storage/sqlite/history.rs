//! Recorded campaign history in the local index.
//!
//! Plans, started runs, terminal worker receipts, supersessions and campaign
//! selections are recorded claims with validated references. They describe
//! what was delivered to this store and confer no policy, verification or
//! release authority.

use super::contention::data_version;
use super::publication::check_current_database;
use super::{IndexSchemaError, StoreEvidenceIndex, verify_schema};
use crate::acquisition::{AcquisitionOutcome, AcquisitionReceipt};
use eqm_domain::{CampaignId, IdParseError, PlanId, RunId, Sha256Digest};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Campaign history could not be recorded or read as requested.
#[derive(Debug)]
pub enum CampaignHistoryError {
    /// Index schema or connection configuration failed its validation.
    Schema(IndexSchemaError),
    /// The store, database entry or connection identity is no longer trusted.
    Index(super::IndexPublicationError),
    /// No acquisition plan of this identity was recorded.
    UnknownPlan,
    /// The plan is recorded with a different exact digest.
    PlanConflict,
    /// The run was never started under the plan.
    UnknownRun,
    /// The campaign has no started run under the plan.
    UnknownCampaign,
    /// The receipt names a different plan digest.
    ReceiptMismatch,
    /// A terminal receipt already records a different outcome.
    TerminalConflict,
    /// The supersession relates a campaign to itself or closes a cycle.
    SupersessionCycle,
    /// The campaign to supersede is the plan's current selection.
    SelectedCampaign,
    /// The campaign to select is superseded under the plan.
    Superseded,
    /// A stored identity, selection or receipt code is not valid.
    CorruptRecord,
    /// An SQLite operation failed.
    Sqlite(rusqlite::Error),
}

impl Display for CampaignHistoryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Schema(error) => write!(formatter, "evidence index is unusable: {error}"),
            Self::Index(error) => write!(formatter, "evidence index is unavailable: {error}"),
            Self::UnknownPlan => formatter.write_str("acquisition plan is not recorded"),
            Self::PlanConflict => formatter.write_str("acquisition plan has a different digest"),
            Self::UnknownRun => formatter.write_str("campaign run was not started"),
            Self::UnknownCampaign => formatter.write_str("campaign has no started run"),
            Self::ReceiptMismatch => formatter.write_str("receipt names a different plan"),
            Self::TerminalConflict => {
                formatter.write_str("campaign run already has a terminal receipt")
            }
            Self::SupersessionCycle => formatter.write_str("campaign supersession closes a cycle"),
            Self::SelectedCampaign => {
                formatter.write_str("campaign is the current selection of its plan")
            }
            Self::Superseded => formatter.write_str("campaign is superseded"),
            Self::CorruptRecord => formatter.write_str("stored campaign record is not valid"),
            Self::Sqlite(error) => write!(formatter, "campaign history operation failed: {error}"),
        }
    }
}

impl Error for CampaignHistoryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Schema(error) => Some(error),
            Self::Index(error) => Some(error),
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for CampaignHistoryError {
    fn from(error: rusqlite::Error) -> Self {
        if super::contention::is_busy(&error) {
            Self::Index(super::IndexPublicationError::Busy)
        } else {
            Self::Sqlite(error)
        }
    }
}

impl From<IndexSchemaError> for CampaignHistoryError {
    fn from(error: IndexSchemaError) -> Self {
        match &error {
            IndexSchemaError::Sqlite(sqlite) if super::contention::is_busy(sqlite) => {
                Self::Index(super::IndexPublicationError::Busy)
            }
            _ => Self::Schema(error),
        }
    }
}

impl From<IdParseError> for CampaignHistoryError {
    fn from(_: IdParseError) -> Self {
        Self::CorruptRecord
    }
}

type HistoryResult<T> = Result<T, CampaignHistoryError>;

/// Recorded state of one campaign run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunState {
    /// The run started and no terminal worker receipt exists.
    Unfinished,
    /// A terminal worker receipt exists.
    Terminal(AcquisitionOutcome),
}

/// One started run of a campaign under a plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordedRun {
    run: RunId,
    state: RunState,
}

impl RecordedRun {
    /// Exact run identity.
    #[must_use]
    pub const fn run(&self) -> &RunId {
        &self.run
    }
    /// Recorded terminal state.
    #[must_use]
    pub const fn state(&self) -> RunState {
        self.state
    }
}

/// Every started run of one campaign under a plan, in run order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordedCampaign {
    campaign: CampaignId,
    superseded: bool,
    runs: Vec<RecordedRun>,
}

impl RecordedCampaign {
    /// Exact campaign identity.
    #[must_use]
    pub const fn campaign(&self) -> &CampaignId {
        &self.campaign
    }
    /// Whether a directed supersession replaces this campaign.
    #[must_use]
    pub const fn superseded(&self) -> bool {
        self.superseded
    }
    /// Whether the campaign started at least one run and all ended terminally.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.runs.is_empty()
            && self
                .runs
                .iter()
                .all(|run| matches!(run.state, RunState::Terminal(_)))
    }
    /// Started runs in run order.
    #[must_use]
    pub fn runs(&self) -> &[RecordedRun] {
        &self.runs
    }
}

fn outcome_code(outcome: AcquisitionOutcome) -> i64 {
    match outcome {
        AcquisitionOutcome::Completed => 1,
        AcquisitionOutcome::Failed => 2,
        AcquisitionOutcome::Cancelled => 3,
    }
}

fn decode_outcome(code: i64) -> Option<AcquisitionOutcome> {
    match code {
        1 => Some(AcquisitionOutcome::Completed),
        2 => Some(AcquisitionOutcome::Failed),
        3 => Some(AcquisitionOutcome::Cancelled),
        _ => None,
    }
}

/// Requires a recorded plan, recording it first when a digest is supplied.
fn require_plan(
    connection: &Connection,
    plan: &PlanId,
    plan_digest: Option<Sha256Digest>,
) -> HistoryResult<()> {
    let Some(plan_digest) = plan_digest else {
        return if plan_digest_of(connection, plan)?.is_some() {
            Ok(())
        } else {
            Err(CampaignHistoryError::UnknownPlan)
        };
    };
    connection.execute(
        "INSERT INTO main.acquisition_plans (plan, digest)
         SELECT ?1, ?2 WHERE NOT EXISTS (
             SELECT 1 FROM main.acquisition_plans WHERE plan = ?1
         )",
        params![plan.as_str(), plan_digest.as_bytes().as_slice()],
    )?;
    if plan_digest_of(connection, plan)?.as_deref() == Some(plan_digest.as_bytes().as_slice()) {
        Ok(())
    } else {
        Err(CampaignHistoryError::PlanConflict)
    }
}

/// The exact digest recorded for a plan, if the plan is recorded.
fn plan_digest_of(connection: &Connection, plan: &PlanId) -> HistoryResult<Option<Vec<u8>>> {
    Ok(connection
        .query_row(
            "SELECT digest FROM main.acquisition_plans WHERE plan = ?1",
            [plan.as_str()],
            |row| row.get(0),
        )
        .optional()?)
}

/// Returns the bytes of a stored text value as SQLite holds them.
fn stored_bytes(value: ValueRef<'_>) -> rusqlite::Result<Vec<u8>> {
    match value {
        ValueRef::Text(bytes) => Ok(bytes.to_vec()),
        ValueRef::Null => Ok(Vec::new()),
        _ => Err(rusqlite::Error::InvalidColumnType(
            0,
            "stored text".to_owned(),
            rusqlite::types::Type::Text,
        )),
    }
}

/// Decodes a stored text value, reporting bytes that are not UTF-8.
fn stored_text(bytes: &[u8]) -> HistoryResult<String> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| CampaignHistoryError::CorruptRecord)
}

fn ensure_recorded_history(connection: &Connection, stamp: i64) -> HistoryResult<()> {
    if data_version(connection)? == stamp {
        return Ok(());
    }
    Err(CampaignHistoryError::Index(
        super::IndexPublicationError::Busy,
    ))
}

/// Validates the plan's recorded campaign, run and receipt rows.
fn validate_recorded_runs(connection: &Connection, plan: &PlanId) -> HistoryResult<()> {
    campaign_history(connection, plan).map(|_| ())?;
    // A receipt without its started run cannot be seen when reading runs.
    let orphan: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.worker_receipts AS receipt
         WHERE receipt.plan = ?1 AND NOT EXISTS (
             SELECT 1 FROM main.campaign_runs AS run
             WHERE run.plan = receipt.plan AND run.campaign = receipt.campaign
               AND run.run = receipt.run
         ))",
        [plan.as_str()],
        |row| row.get(0),
    )?;
    if orphan {
        return Err(CampaignHistoryError::CorruptRecord);
    }
    Ok(())
}

/// Checks the recorded identifiers, receipts and campaign references for one plan.
pub(super) fn validate_recorded_history(
    connection: &Connection,
    plan: &PlanId,
) -> HistoryResult<()> {
    if plan_digest_of(connection, plan)?.is_none() {
        let has_history: bool = connection.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM main.campaign_runs WHERE plan = ?1
                 UNION ALL SELECT 1 FROM main.worker_receipts WHERE plan = ?1
                 UNION ALL SELECT 1 FROM main.campaign_supersessions WHERE plan = ?1
                 UNION ALL SELECT 1 FROM main.campaign_selections WHERE plan = ?1
             )",
            [plan.as_str()],
            |row| row.get(0),
        )?;
        return if has_history {
            Err(CampaignHistoryError::CorruptRecord)
        } else {
            Ok(())
        };
    }
    // Each endpoint must resolve to a campaign whose identifier is checked
    // when the corresponding started run is decoded below.
    let dangling_supersession: bool = connection.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM main.campaign_supersessions AS edge
            WHERE edge.plan = ?1 AND (
                NOT EXISTS (SELECT 1 FROM main.campaign_runs AS run
                            WHERE run.plan = edge.plan AND run.campaign = edge.superseded)
                OR NOT EXISTS (SELECT 1 FROM main.campaign_runs AS run
                              WHERE run.plan = edge.plan AND run.campaign = edge.replacement)
            )
        )",
        [plan.as_str()],
        |row| row.get(0),
    )?;
    if dangling_supersession {
        return Err(CampaignHistoryError::CorruptRecord);
    }
    validate_recorded_runs(connection, plan)?;
    stored_selection(connection, plan).map(|_| ())
}

/// Reads the stored selection, requiring a recorded, unsuperseded campaign.
/// A selection that violates the record invariant is a corrupt record.
fn stored_selection(connection: &Connection, plan: &PlanId) -> HistoryResult<Option<CampaignId>> {
    require_plan(connection, plan, None)?;
    let selected: Option<Vec<u8>> = connection
        .query_row(
            "SELECT campaign FROM main.campaign_selections WHERE plan = ?1",
            [plan.as_str()],
            |row| stored_bytes(row.get_ref(0)?),
        )
        .optional()?;
    let Some(selected) = selected else {
        return Ok(None);
    };
    let selected = CampaignId::new(stored_text(&selected)?)?;
    if !has_run(connection, plan, &selected)? || is_superseded(connection, plan, &selected)? {
        return Err(CampaignHistoryError::CorruptRecord);
    }
    Ok(Some(selected))
}

fn require_run(
    connection: &Connection,
    plan: &PlanId,
    campaign: &CampaignId,
    run: &RunId,
) -> HistoryResult<()> {
    let started: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.campaign_runs
         WHERE plan = ?1 AND campaign = ?2 AND run = ?3)",
        params![plan.as_str(), campaign.as_str(), run.as_str()],
        |row| row.get(0),
    )?;
    if started {
        Ok(())
    } else {
        Err(CampaignHistoryError::UnknownRun)
    }
}

/// Whether the campaign started at least one run under the plan.
fn has_run(connection: &Connection, plan: &PlanId, campaign: &CampaignId) -> HistoryResult<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.campaign_runs
         WHERE plan = ?1 AND campaign = ?2)",
        params![plan.as_str(), campaign.as_str()],
        |row| row.get(0),
    )?)
}

fn record_run(
    connection: &Connection,
    plan: &PlanId,
    plan_digest: Sha256Digest,
    campaign: &CampaignId,
    run: &RunId,
) -> HistoryResult<()> {
    require_plan(connection, plan, Some(plan_digest))?;
    connection.execute(
        "INSERT INTO main.campaign_runs (plan, campaign, run)
         SELECT ?1, ?2, ?3 WHERE NOT EXISTS (
             SELECT 1 FROM main.campaign_runs
             WHERE plan = ?1 AND campaign = ?2 AND run = ?3
         )",
        params![plan.as_str(), campaign.as_str(), run.as_str()],
    )?;
    Ok(())
}

fn record_receipt(
    connection: &Connection,
    plan: &PlanId,
    campaign: &CampaignId,
    run: &RunId,
    receipt: &AcquisitionReceipt,
) -> HistoryResult<()> {
    let recorded: Option<Vec<u8>> = connection
        .query_row(
            "SELECT digest FROM main.acquisition_plans WHERE plan = ?1",
            [plan.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    match recorded {
        None => return Err(CampaignHistoryError::UnknownPlan),
        Some(recorded) if recorded != receipt.plan_digest.as_bytes() => {
            return Err(CampaignHistoryError::ReceiptMismatch);
        }
        Some(_) => {}
    }
    require_run(connection, plan, campaign, run)?;
    let outcome = receipt.outcome;
    connection.execute(
        "INSERT INTO main.worker_receipts (plan, campaign, run, outcome)
         SELECT ?1, ?2, ?3, ?4 WHERE NOT EXISTS (
             SELECT 1 FROM main.worker_receipts
             WHERE plan = ?1 AND campaign = ?2 AND run = ?3
         )",
        params![
            plan.as_str(),
            campaign.as_str(),
            run.as_str(),
            outcome_code(outcome)
        ],
    )?;
    let recorded: Option<i64> = connection
        .query_row(
            "SELECT outcome FROM main.worker_receipts
             WHERE plan = ?1 AND campaign = ?2 AND run = ?3",
            params![plan.as_str(), campaign.as_str(), run.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    match recorded.and_then(decode_outcome) {
        Some(recorded) if recorded == outcome => Ok(()),
        Some(_) => Err(CampaignHistoryError::TerminalConflict),
        None => Err(CampaignHistoryError::CorruptRecord),
    }
}

/// Whether a directed supersession replaces the campaign under the plan.
fn is_superseded(
    connection: &Connection,
    plan: &PlanId,
    campaign: &CampaignId,
) -> HistoryResult<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.campaign_supersessions
         WHERE plan = ?1 AND superseded = ?2)",
        params![plan.as_str(), campaign.as_str()],
        |row| row.get(0),
    )?)
}

fn supersession_closes_cycle(
    connection: &Connection,
    plan: &PlanId,
    superseded: &CampaignId,
    replacement: &CampaignId,
) -> HistoryResult<bool> {
    Ok(connection.query_row(
        "WITH RECURSIVE chain(campaign) AS (
             SELECT ?2
             UNION
             SELECT next.replacement
             FROM main.campaign_supersessions AS next
             JOIN chain ON next.superseded = chain.campaign
             WHERE next.plan = ?1
         )
         SELECT EXISTS(SELECT 1 FROM chain WHERE campaign = ?3)",
        params![plan.as_str(), replacement.as_str(), superseded.as_str()],
        |row| row.get(0),
    )?)
}

fn record_supersession(
    connection: &Connection,
    plan: &PlanId,
    superseded: &CampaignId,
    replacement: &CampaignId,
) -> HistoryResult<()> {
    // The verified schema retains its reachability constraint at insertion.
    connection.execute(
        "INSERT INTO main.campaign_supersessions (plan, superseded, replacement)
         SELECT ?1, ?2, ?3 WHERE NOT EXISTS (
             SELECT 1 FROM main.campaign_supersessions
             WHERE plan = ?1 AND superseded = ?2 AND replacement = ?3
         )",
        params![plan.as_str(), superseded.as_str(), replacement.as_str()],
    )?;
    Ok(())
}

fn select_campaign(
    connection: &Connection,
    plan: &PlanId,
    campaign: &CampaignId,
) -> HistoryResult<Option<CampaignId>> {
    require_plan(connection, plan, None)?;
    if !has_run(connection, plan, campaign)? {
        return Err(CampaignHistoryError::UnknownCampaign);
    }
    if is_superseded(connection, plan, campaign)? {
        return Err(CampaignHistoryError::Superseded);
    }
    let previous = stored_selection(connection, plan)?;
    connection.execute(
        "INSERT INTO main.campaign_selections (plan, campaign) VALUES (?1, ?2)
         ON CONFLICT(plan) DO UPDATE SET campaign = excluded.campaign",
        params![plan.as_str(), campaign.as_str()],
    )?;
    Ok(previous)
}

fn campaign_history(
    connection: &Connection,
    plan: &PlanId,
) -> HistoryResult<Vec<RecordedCampaign>> {
    require_plan(connection, plan, None)?;
    let mut statement = connection.prepare(
        "SELECT runs.campaign, runs.run, receipts.outcome,
                EXISTS(SELECT 1 FROM main.campaign_supersessions AS relation
                       WHERE relation.plan = runs.plan AND relation.superseded = runs.campaign)
         FROM main.campaign_runs AS runs
         LEFT JOIN main.worker_receipts AS receipts
           ON receipts.plan = runs.plan AND receipts.campaign = runs.campaign
          AND receipts.run = runs.run
         WHERE runs.plan = ?1
         ORDER BY runs.campaign, runs.run",
    )?;
    let rows = statement.query_map(params![plan.as_str()], |row| {
        let campaign = stored_bytes(row.get_ref(0)?)?;
        let run = stored_bytes(row.get_ref(1)?)?;
        let outcome: Option<i64> = row.get(2)?;
        let superseded: bool = row.get(3)?;
        Ok((campaign, run, outcome, superseded))
    })?;
    let mut history: Vec<RecordedCampaign> = Vec::new();
    for row in rows {
        let (campaign, run, outcome, superseded) = row?;
        let (campaign, run) = (stored_text(&campaign)?, stored_text(&run)?);
        let state = match outcome {
            None => RunState::Unfinished,
            Some(code) => {
                RunState::Terminal(decode_outcome(code).ok_or(CampaignHistoryError::CorruptRecord)?)
            }
        };
        let run = RecordedRun {
            run: RunId::new(run)?,
            state,
        };
        match history.last_mut() {
            Some(last) if last.campaign.as_str() == campaign => last.runs.push(run),
            _ => history.push(RecordedCampaign {
                campaign: CampaignId::new(campaign)?,
                superseded,
                runs: vec![run],
            }),
        }
    }
    Ok(history)
}

fn selected_campaign(connection: &Connection, plan: &PlanId) -> HistoryResult<Option<CampaignId>> {
    validate_recorded_history(connection, plan)?;
    stored_selection(connection, plan)
}

impl StoreEvidenceIndex<'_> {
    /// Records one started campaign run under an exact acquisition plan.
    pub fn record_campaign_run(
        &mut self,
        plan: &PlanId,
        plan_digest: Sha256Digest,
        campaign: &CampaignId,
        run: &RunId,
    ) -> HistoryResult<()> {
        let _deadline = self.deadline.start(self.busy_budget().duration());
        let stamp = self.validate_history_before_write(plan)?;
        self.guarded(Some(stamp), |connection| {
            record_run(connection, plan, plan_digest, campaign, run)
        })
    }

    /// Records the terminal worker receipt of one started run.
    ///
    /// The receipt must name the exact digest of the recorded plan. The first
    /// terminal outcome of a run is immutable.
    pub fn record_worker_receipt(
        &mut self,
        plan: &PlanId,
        campaign: &CampaignId,
        run: &RunId,
        receipt: &AcquisitionReceipt,
    ) -> HistoryResult<()> {
        let _deadline = self.deadline.start(self.busy_budget().duration());
        let stamp = self.validate_history_before_write(plan)?;
        self.guarded(Some(stamp), |connection| {
            record_receipt(connection, plan, campaign, run, receipt)
        })
    }

    /// Records that one recorded campaign supersedes another under the plan.
    ///
    /// The superseded campaign must not be the plan's current selection.
    pub fn record_campaign_supersession(
        &mut self,
        plan: &PlanId,
        superseded: &CampaignId,
        replacement: &CampaignId,
    ) -> HistoryResult<()> {
        let _deadline = self.deadline.start(self.busy_budget().duration());
        let stamp = self.validate_history_before_write(plan)?;
        self.guarded(None, |connection| {
            require_plan(connection, plan, None)?;
            if superseded == replacement {
                return Err(CampaignHistoryError::SupersessionCycle);
            }
            if stored_selection(connection, plan)?.as_ref() == Some(superseded) {
                return Err(CampaignHistoryError::SelectedCampaign);
            }
            for campaign in [superseded, replacement] {
                if !has_run(connection, plan, campaign)? {
                    return Err(CampaignHistoryError::UnknownCampaign);
                }
            }
            if supersession_closes_cycle(connection, plan, superseded, replacement)? {
                return Err(CampaignHistoryError::SupersessionCycle);
            }
            Ok(())
        })?;
        self.guarded(Some(stamp), |connection| {
            record_supersession(connection, plan, superseded, replacement)
        })
    }

    /// Records the explicitly selected campaign of a plan and returns the
    /// selection it replaces, if any.
    ///
    /// The selection is stored metadata. Evaluation authority comes from
    /// protected policy, not from this record.
    pub fn select_campaign(
        &mut self,
        plan: &PlanId,
        campaign: &CampaignId,
    ) -> HistoryResult<Option<CampaignId>> {
        let _deadline = self.deadline.start(self.busy_budget().duration());
        let stamp = self.validate_history_before_write(plan)?;
        self.guarded(Some(stamp), |connection| {
            select_campaign(connection, plan, campaign)
        })
    }

    /// Reads every recorded campaign of a plan with its runs and receipts.
    pub fn campaign_history(&mut self, plan: &PlanId) -> HistoryResult<Vec<RecordedCampaign>> {
        let _deadline = self.deadline.start(self.busy_budget().duration());
        self.guarded(None, |connection| {
            validate_recorded_history(connection, plan)?;
            campaign_history(connection, plan)
        })
    }

    /// Reads the explicitly selected campaign of a plan, if recorded.
    pub fn selected_campaign(&mut self, plan: &PlanId) -> HistoryResult<Option<CampaignId>> {
        let _deadline = self.deadline.start(self.busy_budget().duration());
        self.guarded(None, |connection| selected_campaign(connection, plan))
    }

    /// Validates the plan's recorded history without the writer lock and
    /// samples the index version before the read snapshot. A concurrent
    /// commit after that sample invalidates the observation conservatively.
    fn validate_history_before_write(&mut self, plan: &PlanId) -> HistoryResult<i64> {
        check_current_database(self.store, &self.database, &self.index.connection)
            .map_err(CampaignHistoryError::Index)?;
        let stamp = data_version(&self.index.connection)?;
        let transaction = self
            .index
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        verify_schema(&transaction)?;
        validate_recorded_history(&transaction, plan)?;
        transaction.commit()?;
        Ok(stamp)
    }

    /// Runs one history operation against the retained store and database.
    ///
    /// The named database entry and SQLite's open-file identity are checked
    /// before the operation and again after a write's mutation, immediately
    /// before it commits, as for evidence publication. Reads use a deferred
    /// transaction and take no write lock.
    fn guarded<T>(
        &mut self,
        write_stamp: Option<i64>,
        operation: impl FnOnce(&Connection) -> HistoryResult<T>,
    ) -> HistoryResult<T> {
        let store = self.store;
        let database = &self.database;
        check_current_database(store, database, &self.index.connection)
            .map_err(CampaignHistoryError::Index)?;
        let behavior = if write_stamp.is_some() {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        };
        let transaction = self.index.connection.transaction_with_behavior(behavior)?;
        if let Some(stamp) = write_stamp {
            ensure_recorded_history(&transaction, stamp)?;
        }
        verify_schema(&transaction)?;
        let result = operation(&transaction)?;
        if write_stamp.is_some() {
            check_current_database(store, database, &transaction)
                .map_err(CampaignHistoryError::Index)?;
            transaction.commit()?;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{StoreLocation, initialize_store_roots};
    use rusqlite::config::DbConfig;
    use rusqlite::params;

    /// Messages raised by the schema rules of version 2.
    const REFUSALS: [&str; 11] = [
        "recorded campaign history is immutable",
        "campaign run names an unrecorded plan",
        "worker receipt names a run that was not started",
        "campaign supersession names an unrecorded plan",
        "superseded campaign has no started run",
        "replacement campaign has no started run",
        "campaign supersession closes a cycle",
        "superseded campaign is the current selection",
        "a plan keeps its selection row",
        "selected campaign has no started run",
        "selected campaign is superseded",
    ];

    struct Fixture {
        _directory: tempfile::TempDir,
        store: crate::storage::StoreRoots,
        plan: PlanId,
        first: CampaignId,
        second: CampaignId,
        run: RunId,
        digest: Sha256Digest,
    }

    fn fixture() -> Result<Fixture, Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        Ok(Fixture {
            store,
            plan: PlanId::new("fixture.plan")?,
            first: CampaignId::new("fixture.first")?,
            second: CampaignId::new("fixture.second")?,
            run: RunId::new("fixture.run")?,
            digest: Sha256Digest::hash_content(b"approved plan"),
            _directory: directory,
        })
    }

    fn receipt(plan_digest: Sha256Digest, outcome: AcquisitionOutcome) -> AcquisitionReceipt {
        AcquisitionReceipt {
            plan_digest,
            outcome,
        }
    }

    #[test]
    fn a_long_supersession_path_rejects_a_cycle_and_preserves_every_edge()
    -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let mut writer = StoreEvidenceIndex::open(&fixture.store)?;
        let campaigns = (0..=256)
            .map(|index| CampaignId::new(format!("campaign.member{index:03}")))
            .collect::<Result<Vec<_>, _>>()?;
        let first = campaigns.first().ok_or("first campaign")?;
        let last = campaigns.last().ok_or("last campaign")?;
        let transaction = writer.index.connection.transaction()?;
        require_plan(&transaction, &fixture.plan, Some(fixture.digest))?;
        for campaign in &campaigns {
            transaction.execute(
                "INSERT INTO main.campaign_runs VALUES (?1, ?2, ?3)",
                params![
                    fixture.plan.as_str(),
                    campaign.as_str(),
                    fixture.run.as_str()
                ],
            )?;
        }
        for pair in campaigns.windows(2) {
            transaction.execute(
                "INSERT INTO main.campaign_supersessions VALUES (?1, ?2, ?3)",
                params![fixture.plan.as_str(), pair[0].as_str(), pair[1].as_str()],
            )?;
        }
        transaction.commit()?;
        assert!(matches!(
            writer.record_campaign_supersession(&fixture.plan, last, first),
            Err(CampaignHistoryError::SupersessionCycle)
        ));
        let history = writer.campaign_history(&fixture.plan)?;
        assert_eq!(history.len(), campaigns.len());
        assert_eq!(
            history.iter().filter(|entry| entry.superseded()).count(),
            campaigns.len() - 1
        );
        Ok(())
    }

    #[test]
    fn unfinished_runs_stay_distinct_and_terminal_receipts_are_immutable()
    -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let Fixture {
            store,
            plan,
            first,
            second,
            run,
            digest,
            ..
        } = fixture;
        let other = Sha256Digest::hash_content(b"another plan");
        {
            let mut writer = StoreEvidenceIndex::open(&store)?;
            writer.record_campaign_run(&plan, digest, &first, &run)?;
            writer.record_campaign_run(&plan, digest, &first, &run)?;
            writer.record_campaign_run(&plan, digest, &second, &run)?;
            assert!(matches!(
                writer.record_campaign_run(&plan, other, &first, &run),
                Err(CampaignHistoryError::PlanConflict)
            ));
            let history = writer.campaign_history(&plan)?;
            assert_eq!(history.len(), 2);
            assert!(!history[0].is_complete());
            assert_eq!(history[0].runs()[0].state(), RunState::Unfinished);
            let never = RunId::new("never.started")?;
            let completed = || receipt(digest, AcquisitionOutcome::Completed);
            assert!(matches!(
                writer.record_worker_receipt(&plan, &first, &never, &completed()),
                Err(CampaignHistoryError::UnknownRun)
            ));
            let foreign = PlanId::new("other.plan")?;
            assert!(matches!(
                writer.record_worker_receipt(&foreign, &first, &run, &completed()),
                Err(CampaignHistoryError::UnknownPlan)
            ));
            assert!(matches!(
                writer.record_worker_receipt(
                    &plan,
                    &first,
                    &run,
                    &receipt(other, AcquisitionOutcome::Completed)
                ),
                Err(CampaignHistoryError::ReceiptMismatch)
            ));
            let failed = receipt(digest, AcquisitionOutcome::Failed);
            writer.record_worker_receipt(&plan, &first, &run, &failed)?;
            writer.record_worker_receipt(&plan, &first, &run, &failed)?;
            assert!(matches!(
                writer.record_worker_receipt(&plan, &first, &run, &completed()),
                Err(CampaignHistoryError::TerminalConflict)
            ));
            assert_eq!(
                writer.campaign_history(&plan)?[0].runs()[0].state(),
                RunState::Terminal(AcquisitionOutcome::Failed)
            );
        }
        let mut reopened = StoreEvidenceIndex::open(&store)?;
        let history = reopened.campaign_history(&plan)?;
        assert_eq!(history.len(), 2);
        assert!(history[0].is_complete());
        assert!(!history[1].is_complete());
        assert_eq!(history[1].runs()[0].state(), RunState::Unfinished);
        reopened.record_worker_receipt(
            &plan,
            &second,
            &run,
            &receipt(digest, AcquisitionOutcome::Completed),
        )?;
        assert!(reopened.campaign_history(&plan)?[1].is_complete());

        // A stored terminal receipt is immutable in the schema: an external
        // update, replacement or a write without foreign-key enforcement
        // cannot turn the recorded failure into a completion or add a receipt
        // for a run that never started.
        let index = store.index_directory()?.join("evidence.sqlite3");
        let external = Connection::open(&index)?;
        external.pragma_update(None, "foreign_keys", false)?;
        let refusal = |sql: String| {
            external.execute_batch(&sql).err().map_or_else(
                || "statement was accepted".to_owned(),
                |error| error.to_string(),
            )
        };
        assert!(
            refusal(format!(
                "INSERT INTO main.worker_receipts (plan, campaign, run, outcome)
             VALUES ('{plan}', 'never.started', 'run', 1);"
            ))
            .contains("worker receipt names a run that was not started")
        );
        assert!(
            refusal(format!(
                "INSERT OR REPLACE INTO main.worker_receipts (plan, campaign, run, outcome)
             VALUES ('{plan}', '{first}', '{run}', 1);"
            ))
            .contains("recorded campaign history is immutable")
        );
        assert!(
            refusal(format!(
                "UPDATE main.worker_receipts SET outcome = 1
             WHERE plan = '{plan}' AND campaign = '{first}';"
            ))
            .contains("recorded campaign history is immutable")
        );
        drop(external);
        assert_eq!(
            reopened.campaign_history(&plan)?[0].runs()[0].state(),
            RunState::Terminal(AcquisitionOutcome::Failed)
        );
        // Superseding the current selection is refused by the schema even
        // when the relation would close no cycle.
        assert_eq!(reopened.select_campaign(&plan, &first)?, None);
        let external = Connection::open(&index)?;
        let message = external
            .execute_batch(&format!(
                "INSERT INTO main.campaign_supersessions (plan, superseded, replacement)
                 VALUES ('{plan}', '{first}', '{second}');"
            ))
            .err()
            .map_or_else(
                || "statement was accepted".to_owned(),
                |error| error.to_string(),
            );
        assert!(
            message.contains("superseded campaign is the current selection"),
            "{message}"
        );
        drop(external);
        assert!(!reopened.campaign_history(&plan)?[0].superseded());
        Ok(())
    }

    #[test]
    fn supersession_and_selection_validate_references_and_keep_history()
    -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let Fixture {
            store,
            plan,
            first,
            second,
            run,
            digest,
            ..
        } = fixture;
        let third = CampaignId::new("fixture.third")?;
        let unknown = CampaignId::new("fixture.unknown")?;
        let other = "fixture.other.plan";
        let other_plan = PlanId::new(other)?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        for campaign in [&first, &second, &third] {
            writer.record_campaign_run(&plan, digest, campaign, &run)?;
        }
        // One recorded execution attempt of the first campaign.
        writer.index.connection.execute(
            "INSERT INTO main.execution_attempts (subject, plan, campaign, run, logical_case, attempt)
             VALUES (X'7375626A656374', ?1, ?2, ?3, 'case', 'attempt')",
            params![plan.as_str(), first.as_str(), run.as_str()],
        )?;

        assert!(matches!(
            writer.record_campaign_supersession(&plan, &first, &unknown),
            Err(CampaignHistoryError::UnknownCampaign)
        ));
        // The schema itself refuses a relation to a campaign without a run.
        assert!(
            writer
                .index
                .connection
                .execute(
                    "INSERT INTO main.campaign_supersessions (plan, superseded, replacement)
                     VALUES (?1, ?2, ?3)",
                    params![plan.as_str(), first.as_str(), unknown.as_str()],
                )
                .is_err()
        );
        assert!(matches!(
            writer.record_campaign_supersession(&plan, &first, &first),
            Err(CampaignHistoryError::SupersessionCycle)
        ));
        assert!(matches!(
            writer.select_campaign(&plan, &unknown),
            Err(CampaignHistoryError::UnknownCampaign)
        ));
        assert_eq!(writer.selected_campaign(&plan)?, None);
        assert_eq!(writer.select_campaign(&plan, &first)?, None);
        // The current selection cannot be superseded while it is selected.
        assert!(matches!(
            writer.record_campaign_supersession(&plan, &first, &second),
            Err(CampaignHistoryError::SelectedCampaign)
        ));
        assert_eq!(writer.select_campaign(&plan, &third)?, Some(first.clone()));
        // The replaced selection is no longer protected.
        writer.record_campaign_supersession(&plan, &first, &second)?;
        writer.record_campaign_supersession(&plan, &second, &third)?;
        // The current selection is reported before the relation is examined.
        assert!(matches!(
            writer.record_campaign_supersession(&plan, &third, &first),
            Err(CampaignHistoryError::SelectedCampaign)
        ));
        assert!(matches!(
            writer.select_campaign(&plan, &first),
            Err(CampaignHistoryError::Superseded)
        ));
        assert_eq!(writer.select_campaign(&plan, &third)?, Some(third.clone()));
        let history = writer.campaign_history(&plan)?;
        assert_eq!(history.len(), 3);
        assert_eq!(
            history
                .iter()
                .map(RecordedCampaign::superseded)
                .collect::<Vec<_>>(),
            [true, true, false]
        );
        assert_eq!(history[0].runs().len(), 1);
        let retained: i64 = writer.index.connection.query_row(
            "SELECT count(*) FROM main.execution_attempts WHERE plan = ?1 AND campaign = ?2",
            params![plan.as_str(), first.as_str()],
            |row| row.get(0),
        )?;
        assert_eq!(retained, 1);
        drop(writer);

        let mut reopened = StoreEvidenceIndex::open(&store)?;
        assert_eq!(reopened.selected_campaign(&plan)?, Some(third.clone()));
        assert_eq!(reopened.campaign_history(&plan)?, history);

        // The schema itself refuses relations that the API never records: a
        // campaign without a started run, a relation that closes a cycle and a
        // selection without a started run. Nothing is stored by these attempts.
        let index = store.index_directory()?.join("evidence.sqlite3");
        let external = Connection::open(&index)?;
        let refusal = |sql: String| -> String {
            external.execute_batch(&sql).err().map_or_else(
                || "statement was accepted".to_owned(),
                |error| error.to_string(),
            )
        };
        // Every refusal below must come from a schema rule, never from a
        // syntax error or a constraint another case already covers.
        let refused = |sql: String| {
            let message = refusal(sql);
            REFUSALS.iter().any(|reason| message.contains(reason))
        };
        let refused_because = |sql: String, reason: &str| {
            assert!(
                refusal(sql).contains(reason),
                "not refused because: {reason}"
            );
        };
        let zeros = "00".repeat(32);
        // Recorded history is append-only in the schema: an existing plan,
        // run, receipt or supersession cannot be updated or deleted, so a
        // stored terminal receipt or relation cannot be rewritten.
        assert!(refused(format!(
            "UPDATE main.campaign_runs SET run = 'rewritten'
             WHERE plan = '{plan}' AND campaign = '{first}';"
        )));
        assert!(refused(format!(
            "UPDATE main.campaign_supersessions SET replacement = '{unknown}'
             WHERE plan = '{plan}' AND superseded = '{first}';"
        )));
        assert!(refused(format!(
            "DELETE FROM main.campaign_runs WHERE plan = '{plan}';"
        )));
        assert!(refused(format!(
            "UPDATE main.acquisition_plans SET digest = X'{zeros}'
             WHERE plan = '{plan}';"
        )));
        assert!(refused(format!(
            "UPDATE main.campaign_selections SET campaign = '{unknown}'
             WHERE plan = '{plan}';"
        )));
        // Replacement conflict handling and changes of the key columns
        // cannot bypass the append-only rules.
        assert!(refused(format!(
            "INSERT OR REPLACE INTO main.acquisition_plans (plan, digest)
             VALUES ('{plan}', X'{zeros}');"
        )));
        assert!(refused(format!(
            "INSERT OR REPLACE INTO main.campaign_runs (plan, campaign, run)
             VALUES ('{plan}', '{third}', '{run}');"
        )));
        assert!(refused(format!(
            "UPDATE main.campaign_selections SET plan = '{other}'
             WHERE plan = '{plan}';"
        )));
        refused_because(
            format!(
                "INSERT INTO main.campaign_supersessions (plan, superseded, replacement)
                 VALUES ('{plan}', '{first}', '{unknown}');"
            ),
            "replacement campaign has no started run",
        );
        refused_because(
            format!(
                "INSERT INTO main.campaign_supersessions (plan, superseded, replacement)
                 VALUES ('{plan}', '{unknown}', '{first}');"
            ),
            "superseded campaign has no started run",
        );
        // In this plan every relation that would close a cycle also targets
        // the current selection; the chain test isolates cycle refusal.
        assert!(refused(format!(
            "INSERT OR REPLACE INTO main.campaign_selections (plan, campaign)
             VALUES ('{plan}', '{unknown}');"
        )));
        assert!(refused(format!(
            "INSERT OR REPLACE INTO main.campaign_selections (plan, campaign)
             VALUES ('{plan}', '{first}');"
        )));
        // The selection of a plan is only ever replaced under that plan: it
        // The destination below records an unsuperseded campaign with a run,
        // so only the plan-keeping rule refuses the move.
        reopened.record_campaign_run(
            &other_plan,
            Sha256Digest::hash_content(b"other plan"),
            &third,
            &run,
        )?;
        // cannot be moved to another recorded plan, deleted or replaced by a
        // superseded campaign.
        assert!(refused(format!(
            "UPDATE main.campaign_selections SET plan = '{other}'
             WHERE plan = '{plan}';"
        )));
        // With a destination that holds its own selection, a replace that
        // would displace it is refused because a selection row keeps its plan.
        assert_eq!(reopened.select_campaign(&other_plan, &third)?, None);
        refused_because(
            format!(
                "UPDATE OR REPLACE main.campaign_selections
                 SET plan = '{other}' WHERE plan = '{plan}';"
            ),
            "a plan keeps its selection row",
        );
        assert_eq!(
            reopened.selected_campaign(&other_plan)?,
            Some(third.clone())
        );
        assert!(refused(format!(
            "DELETE FROM main.campaign_selections WHERE plan = '{plan}';"
        )));
        drop(external);
        assert_eq!(reopened.campaign_history(&plan)?, history);
        assert_eq!(reopened.campaign_history(&plan)?, history);
        assert_eq!(reopened.selected_campaign(&plan)?, Some(third.clone()));

        // A writer that disables trigger execution for its own connection can
        // store a selection the schema would otherwise refuse. That is
        // equivalent to tampering with the file: the read reports a corrupt
        // record, does not return it as state and does not let a later
        // selection overwrite it. Reconstruction owns repair.
        let index = store.index_directory()?.join("evidence.sqlite3");
        let tampered = Connection::open(index)?;
        assert!(!tampered.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?);
        tampered.execute(
            "UPDATE main.campaign_selections SET campaign = ?2 WHERE plan = ?1",
            params![plan.as_str(), first.as_str()],
        )?;
        drop(tampered);
        assert!(matches!(
            reopened.selected_campaign(&plan),
            Err(CampaignHistoryError::CorruptRecord)
        ));
        assert!(matches!(
            reopened.select_campaign(&plan, &third),
            Err(CampaignHistoryError::CorruptRecord)
        ));
        Ok(())
    }

    #[test]
    fn supersession_cycle_detection_does_not_depend_on_a_depth_bound() -> Result<(), Box<dyn Error>>
    {
        let fixture = fixture()?;
        let Fixture {
            store,
            plan,
            run,
            digest,
            ..
        } = fixture;
        // Digits follow a letter so that every segment stays a valid identifier.
        let names: Vec<String> = (0..1002)
            .map(|n| format!("fixture.chain.campaign.a{n:03}"))
            .collect();
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let transaction = writer.index.connection.transaction()?;
        transaction.execute(
            "INSERT INTO main.acquisition_plans (plan, digest) VALUES (?1, ?2)",
            params![plan.as_str(), digest.as_bytes().as_slice()],
        )?;
        for name in &names {
            transaction.execute(
                "INSERT INTO main.campaign_runs (plan, campaign, run) VALUES (?1, ?2, ?3)",
                params![plan.as_str(), name, run.as_str()],
            )?;
        }
        for pair in names.windows(2) {
            transaction.execute(
                "INSERT INTO main.campaign_supersessions (plan, superseded, replacement)
                 VALUES (?1, ?2, ?3)",
                params![plan.as_str(), pair[0], pair[1]],
            )?;
        }
        transaction.commit()?;
        let first = CampaignId::new(names[0].as_str())?;
        let second = CampaignId::new(names[1].as_str())?;
        let last = CampaignId::new(names[names.len() - 1].as_str())?;
        let edges = |writer: &StoreEvidenceIndex<'_>| -> rusqlite::Result<i64> {
            writer.index.connection.query_row(
                "SELECT count(*) FROM main.campaign_supersessions",
                [],
                |row| row.get(0),
            )
        };
        // Closing the chain is rejected although the path exceeds a thousand
        // relations, and the rejected relation is not stored.
        assert!(matches!(
            writer.record_campaign_supersession(&plan, &last, &first),
            Err(CampaignHistoryError::SupersessionCycle)
        ));
        assert!(matches!(
            writer.record_campaign_supersession(&plan, &last, &first),
            Err(CampaignHistoryError::SupersessionCycle)
        ));
        // The schema rule itself refuses the closing relation.
        let closing = format!(
            "INSERT INTO main.campaign_supersessions (plan, superseded, replacement)
             VALUES ('{plan}', '{last}', '{first}');"
        );
        let message = writer
            .index
            .connection
            .execute_batch(&closing)
            .err()
            .map_or_else(
                || "statement was accepted".to_owned(),
                |error| error.to_string(),
            );
        assert!(
            message.contains("campaign supersession closes a cycle"),
            "{message}"
        );
        assert_eq!(edges(&writer)?, 1001);
        // A relation that closes no cycle is still accepted.
        writer.record_campaign_supersession(&plan, &first, &last)?;
        assert!(matches!(
            writer.record_campaign_supersession(&plan, &last, &second),
            Err(CampaignHistoryError::SupersessionCycle)
        ));
        assert_eq!(edges(&writer)?, 1002);
        Ok(())
    }

    #[test]
    fn replaced_database_is_not_used_for_history_reads_or_writes() -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let Fixture {
            store,
            plan,
            first,
            run,
            digest,
            ..
        } = fixture;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        writer.record_campaign_run(&plan, digest, &first, &run)?;
        let directory = store.index_directory()?;
        std::fs::rename(
            directory.join("evidence.sqlite3"),
            directory.join("parked-database"),
        )?;
        std::fs::write(directory.join("evidence.sqlite3"), b"replacement")?;
        assert!(matches!(
            writer.record_campaign_run(&plan, digest, &first, &run),
            Err(CampaignHistoryError::Index(
                super::super::IndexPublicationError::UnsafeDatabase
            ))
        ));
        assert!(matches!(
            writer.campaign_history(&plan),
            Err(CampaignHistoryError::Index(
                super::super::IndexPublicationError::UnsafeDatabase
            ))
        ));
        assert_eq!(
            std::fs::read(directory.join("evidence.sqlite3"))?,
            b"replacement"
        );
        Ok(())
    }

    #[test]
    fn invalid_identifier_in_a_stored_row_is_reported_as_corrupt() -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let Fixture {
            store,
            plan,
            first,
            run,
            digest,
            ..
        } = fixture;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        writer.record_campaign_run(&plan, digest, &first, &run)?;
        // The schema bounds only the byte length of an identifier. A row
        // written outside the API can therefore carry a value no API call
        // could write; every later operation on the plan fails closed.
        let index = store.index_directory()?.join("evidence.sqlite3");
        let external = Connection::open(&index)?;
        external.execute(
            "INSERT INTO main.campaign_runs (plan, campaign, run)
             SELECT ?1, ?2, 'INVALID' WHERE NOT EXISTS (
                 SELECT 1 FROM main.campaign_runs WHERE plan = ?1 AND campaign = ?2 AND run = 'INVALID'
             )",
            params![plan.as_str(), first.as_str()],
        )?;
        drop(external);
        assert!(matches!(
            writer.campaign_history(&plan),
            Err(CampaignHistoryError::CorruptRecord)
        ));
        assert!(matches!(
            writer.select_campaign(&plan, &first),
            Err(CampaignHistoryError::CorruptRecord)
        ));
        assert!(matches!(
            writer.record_campaign_run(&plan, digest, &first, &RunId::new("another.run")?),
            Err(CampaignHistoryError::CorruptRecord)
        ));
        assert!(matches!(
            writer.selected_campaign(&plan),
            Err(CampaignHistoryError::CorruptRecord)
        ));
        Ok(())
    }

    #[test]
    fn rows_a_run_read_cannot_see_are_validated_before_any_write() -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let Fixture {
            store,
            plan,
            first,
            run,
            digest,
            ..
        } = fixture;
        let hidden = CampaignId::new("fixture.hidden.campaign")?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        writer.record_campaign_run(&plan, digest, &first, &run)?;
        // Only a connection that disables trigger execution can store these
        // rows, and only one that also disables CHECK and foreign-key enforcement
        // can store an outcome code outside the receipt range or an orphan row. A receipt without its run
        // is not visible when runs are read, so every operation validates it
        // first and fails closed.
        let index = store.index_directory()?.join("evidence.sqlite3");
        let tampered = Connection::open(&index)?;
        assert!(!tampered.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?);
        tampered.pragma_update(None, "ignore_check_constraints", true)?;
        tampered.pragma_update(None, "foreign_keys", false)?;
        tampered.execute_batch(&format!(
            "INSERT INTO main.worker_receipts (plan, campaign, run, outcome)
             VALUES ('{plan}', '{hidden}', '{run}', 9);"
        ))?;
        drop(tampered);
        let runs = |writer: &StoreEvidenceIndex<'_>| -> rusqlite::Result<i64> {
            writer.index.connection.query_row(
                "SELECT count(*) FROM main.campaign_runs",
                [],
                |row| row.get(0),
            )
        };
        assert_eq!(runs(&writer)?, 1);
        assert!(matches!(
            writer.campaign_history(&plan),
            Err(CampaignHistoryError::CorruptRecord)
        ));
        assert!(matches!(
            writer.record_campaign_run(&plan, digest, &hidden, &run),
            Err(CampaignHistoryError::CorruptRecord)
        ));
        assert_eq!(runs(&writer)?, 1);
        let tampered = Connection::open(&index)?;
        assert!(!tampered.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?);
        tampered.execute_batch(&format!(
            "DELETE FROM main.worker_receipts WHERE campaign = '{hidden}';
             INSERT INTO main.campaign_selections (plan, campaign)
             VALUES ('{plan}', '{hidden}');"
        ))?;
        drop(tampered);
        // A stored selection of a campaign without a run is validated before
        // that campaign's first run could make it current.
        assert!(matches!(
            writer.selected_campaign(&plan),
            Err(CampaignHistoryError::CorruptRecord)
        ));
        assert!(matches!(
            writer.record_campaign_run(&plan, digest, &hidden, &run),
            Err(CampaignHistoryError::CorruptRecord)
        ));
        assert_eq!(runs(&writer)?, 1);
        Ok(())
    }

    #[test]
    fn orphans_for_an_absent_plan_do_not_gain_a_plan_or_run() -> Result<(), Box<dyn Error>> {
        for with_receipt in [false, true] {
            let fixture = fixture()?;
            let Fixture {
                store,
                plan,
                first,
                run,
                digest,
                ..
            } = fixture;
            let mut writer = StoreEvidenceIndex::open(&store)?;
            let index = store.index_directory()?.join("evidence.sqlite3");
            let fixture_data = Connection::open(&index)?;
            fixture_data.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
            fixture_data.pragma_update(None, "foreign_keys", false)?;
            if with_receipt {
                fixture_data.execute(
                    "INSERT INTO main.worker_receipts (plan, campaign, run, outcome)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        plan.as_str(),
                        first.as_str(),
                        run.as_str(),
                        outcome_code(AcquisitionOutcome::Completed)
                    ],
                )?;
            } else {
                fixture_data.execute(
                    "INSERT INTO main.campaign_selections (plan, campaign) VALUES (?1, ?2)",
                    params![plan.as_str(), first.as_str()],
                )?;
            }
            let before = writer.index.connection.total_changes();
            assert!(matches!(
                writer.campaign_history(&plan),
                Err(CampaignHistoryError::CorruptRecord)
            ));
            assert!(matches!(
                writer.selected_campaign(&plan),
                Err(CampaignHistoryError::CorruptRecord)
            ));
            assert!(matches!(
                writer.record_campaign_run(&plan, digest, &first, &run),
                Err(CampaignHistoryError::CorruptRecord)
            ));
            assert_eq!(writer.index.connection.total_changes(), before);
        }
        Ok(())
    }

    #[test]
    fn supersession_without_both_started_endpoints_cannot_change_history()
    -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let Fixture {
            store,
            plan,
            first,
            second,
            run,
            digest,
            ..
        } = fixture;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        writer.record_campaign_run(&plan, digest, &first, &run)?;
        let index = store.index_directory()?.join("evidence.sqlite3");
        let fixture_data = Connection::open(&index)?;
        fixture_data.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
        fixture_data.pragma_update(None, "foreign_keys", false)?;
        for (superseded, replacement) in [
            (first.as_str(), "INVALID"),
            (first.as_str(), second.as_str()),
            (second.as_str(), first.as_str()),
        ] {
            fixture_data.execute(
                "INSERT INTO main.campaign_supersessions (plan, superseded, replacement)
                 VALUES (?1, ?2, ?3)",
                params![plan.as_str(), superseded, replacement],
            )?;
            let before = writer.index.connection.total_changes();
            assert!(matches!(
                writer.campaign_history(&plan),
                Err(CampaignHistoryError::CorruptRecord)
            ));
            assert!(matches!(
                writer.selected_campaign(&plan),
                Err(CampaignHistoryError::CorruptRecord)
            ));
            assert!(matches!(
                writer.select_campaign(&plan, &first),
                Err(CampaignHistoryError::CorruptRecord)
            ));
            assert!(matches!(
                writer.record_campaign_run(&plan, digest, &second, &run),
                Err(CampaignHistoryError::CorruptRecord)
            ));
            assert_eq!(writer.index.connection.total_changes(), before);
            fixture_data.execute("DELETE FROM main.campaign_supersessions", [])?;
        }
        assert!(!writer.campaign_history(&plan)?[0].superseded());
        Ok(())
    }

    #[test]
    fn a_write_rejects_stale_history_when_another_connection_changed_the_index()
    -> Result<(), Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut writer = StoreEvidenceIndex::open(&store)?;
        let plan = PlanId::new("fixture.plan")?;
        let campaign = CampaignId::new("fixture.campaign")?;
        let hidden = CampaignId::new("fixture.hidden")?;
        let run = RunId::new("fixture.run")?;
        let digest = Sha256Digest::hash_content(b"plan");
        writer.record_campaign_run(&plan, digest, &campaign, &run)?;

        // The history is validated without the writer lock and stamped.
        let unchanged = writer.validate_history_before_write(&plan)?;
        assert!(
            writer
                .guarded(Some(unchanged), |connection| {
                    record_run(connection, &plan, digest, &hidden, &run)
                })
                .is_ok()
        );
        assert_eq!(writer.campaign_history(&plan)?.len(), 2);

        // Another connection then stores a row the schema would refuse. The
        // earlier stamp no longer matches, so the guarded write returns busy
        // before attempting a mutation. A fresh call detects the corruption.
        let stale = writer.validate_history_before_write(&plan)?;
        let index = store.index_directory()?.join("evidence.sqlite3");
        let tampered = Connection::open(&index)?;
        assert!(!tampered.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?);
        tampered.pragma_update(None, "ignore_check_constraints", true)?;
        tampered.pragma_update(None, "foreign_keys", false)?;
        tampered.execute_batch(&format!(
            "INSERT INTO main.worker_receipts (plan, campaign, run, outcome)
             VALUES ('{plan}', '{hidden}', '{run}', 9);"
        ))?;
        drop(tampered);
        assert!(matches!(
            writer.guarded(Some(stale), |connection| {
                record_run(
                    connection,
                    &plan,
                    digest,
                    &hidden,
                    &RunId::new("fixture.new")?,
                )
            }),
            Err(CampaignHistoryError::Index(
                super::super::IndexPublicationError::Busy
            ))
        ));
        assert!(matches!(
            writer.record_campaign_run(&plan, digest, &campaign, &run),
            Err(CampaignHistoryError::CorruptRecord)
        ));
        let runs: i64 = writer.index.connection.query_row(
            "SELECT count(*) FROM main.campaign_runs",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(runs, 2);
        Ok(())
    }

    #[test]
    fn a_schema_commit_between_validation_and_write_is_busy() -> Result<(), Box<dyn Error>> {
        let fixture = fixture()?;
        let mut writer = StoreEvidenceIndex::open(&fixture.store)?;
        let stamp = writer.validate_history_before_write(&fixture.plan)?;
        let other = Connection::open(fixture.store.index_directory()?.join("evidence.sqlite3"))?;
        other.execute_batch("CREATE TABLE unexpected (value INTEGER)")?;
        assert!(matches!(
            writer.guarded(Some(stamp), |_| Err::<(), _>(
                CampaignHistoryError::TerminalConflict
            )),
            Err(CampaignHistoryError::Index(
                super::super::IndexPublicationError::Busy
            ))
        ));
        assert!(matches!(
            writer.record_campaign_run(&fixture.plan, fixture.digest, &fixture.first, &fixture.run),
            Err(CampaignHistoryError::Schema(
                IndexSchemaError::SchemaMismatch
            ))
        ));
        let count: i64 = other.query_row("SELECT count(*) FROM main.campaign_runs", [], |row| {
            row.get(0)
        })?;
        assert_eq!(count, 0);
        Ok(())
    }
}
