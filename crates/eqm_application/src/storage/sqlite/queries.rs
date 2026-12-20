//! Indexed queries by exact evidence coordinates.

use super::publication::check_current_database;
use super::{
    BusyBudget, IndexPublicationError, ReadOnlyEvidenceIndex, StoreEvidenceIndex, verify_schema,
};
use crate::storage::StoreRoots;
use eqm_domain::{CampaignId, Sha256Digest};
use rusqlite::{Connection, TransactionBehavior, params_from_iter, types::Value};
use rustix::fs::Stat;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroUsize;

/// Exact coordinates that a query requires. A coordinate that is `None`
/// places no condition. A query with no condition matches every reference.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CoordinateQuery<'a> {
    /// Exact canonical evidence subject bytes, compared through the stored
    /// attempt key.
    pub subject: Option<&'a [u8]>,
    /// Digest of the admitted evidence specification.
    pub specification: Option<Sha256Digest>,
    /// Digest of the admitted selected policy, which covers the profile
    /// selection.
    pub policy: Option<Sha256Digest>,
    /// Authorized campaign of the execution lineage.
    pub campaign: Option<&'a CampaignId>,
    /// Attempt of the execution lineage.
    pub attempt: Option<&'a str>,
}

/// One committed reference found by a coordinate query.
#[derive(Debug, Eq, PartialEq)]
pub struct LocatedReference {
    attempt: i64,
    raw: Sha256Digest,
    specification: Option<Sha256Digest>,
    policy: Option<Sha256Digest>,
    conflicted: bool,
}

impl LocatedReference {
    /// Stored identifier of the exact execution attempt.
    #[must_use]
    pub const fn attempt(&self) -> i64 {
        self.attempt
    }

    /// Recorded original digest of the committed reference.
    #[must_use]
    pub const fn raw(&self) -> Sha256Digest {
        self.raw
    }

    /// Recorded specification coordinate, or `None` for a reference published
    /// before coordinates were recorded.
    #[must_use]
    pub const fn specification(&self) -> Option<Sha256Digest> {
        self.specification
    }

    /// Recorded selected-policy coordinate, or `None` for a reference
    /// published before coordinates were recorded.
    #[must_use]
    pub const fn policy(&self) -> Option<Sha256Digest> {
        self.policy
    }

    /// Whether the same attempt holds a contradicting normalized assertion.
    #[must_use]
    pub const fn conflicted(&self) -> bool {
        self.conflicted
    }
}

/// A coordinate query could not be answered.
#[derive(Debug)]
pub enum QueryError {
    /// The index, schema or connection configuration failed its validation.
    Index(IndexPublicationError),
    /// A stored coordinate is not a valid digest.
    CorruptCoordinate,
    /// The requested ceiling is unsupported or complete results exceed it.
    LimitExceeded,
}

impl Display for QueryError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Index(error) => write!(f, "evidence index unavailable: {error}"),
            Self::CorruptCoordinate => f.write_str("stored evidence coordinate is invalid"),
            Self::LimitExceeded => f.write_str("evidence reference query exceeds its result limit"),
        }
    }
}

impl Error for QueryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Index(error) => Some(error),
            _ => None,
        }
    }
}

impl From<super::IndexSchemaError> for QueryError {
    fn from(error: super::IndexSchemaError) -> Self {
        match &error {
            super::IndexSchemaError::Sqlite(sqlite) if super::contention::is_busy(sqlite) => {
                Self::Index(IndexPublicationError::Busy)
            }
            _ => Self::Index(IndexPublicationError::Schema(error)),
        }
    }
}

impl From<IndexPublicationError> for QueryError {
    fn from(error: IndexPublicationError) -> Self {
        Self::Index(error)
    }
}

impl From<rusqlite::Error> for QueryError {
    fn from(error: rusqlite::Error) -> Self {
        IndexPublicationError::from(error).into()
    }
}

fn digest(bytes: Option<Vec<u8>>) -> Result<Option<Sha256Digest>, QueryError> {
    bytes
        .map(|bytes| {
            let bytes: [u8; 32] = bytes
                .try_into()
                .map_err(|_| QueryError::CorruptCoordinate)?;
            Ok(Sha256Digest::from_bytes(bytes))
        })
        .transpose()
}

/// One query as fixed SQL with only its present conditions and bindings.
struct Selection {
    /// From and join clauses naming the reference rows that match.
    matching: String,
    /// Condition text with numbered parameters.
    condition: String,
    bindings: Vec<Value>,
}

/// Builds the joins and conditions of one query.
///
/// Each present condition is an equality on a stored key or indexed column, so
/// SQLite can seek through the attempt key or one of the coordinate or
/// lineage indexes instead of testing every reference. A specification or
/// policy condition joins the coordinate rows, so a reference without recorded
/// coordinates cannot match it; without such a condition the coordinate rows
/// are joined optionally.
fn select(query: &CoordinateQuery<'_>) -> Selection {
    let lineage = query.subject.is_some() || query.campaign.is_some() || query.attempt.is_some();
    let coordinates = query.specification.is_some() || query.policy.is_some();
    let mut matching = String::from(" FROM main.committed_evidence AS ref");
    if lineage {
        matching.push_str(
            " JOIN main.execution_attempts AS attempt_row ON attempt_row.id = ref.attempt_id",
        );
    }
    matching.push_str(if coordinates {
        " JOIN main.evidence_coordinates AS coordinates
             ON coordinates.attempt_id = ref.attempt_id AND coordinates.raw_digest = ref.raw_digest"
    } else {
        " LEFT JOIN main.evidence_coordinates AS coordinates
             ON coordinates.attempt_id = ref.attempt_id AND coordinates.raw_digest = ref.raw_digest"
    });
    let mut condition = String::from(" WHERE 1 = 1");
    let mut bindings = Vec::new();
    let bind = |column: &str, value: Value, condition: &mut String, bindings: &mut Vec<Value>| {
        let parameter = bindings.len() + 1;
        condition.push_str(&format!(" AND {column} = ?{parameter}"));
        bindings.push(value);
    };
    if let Some(subject) = query.subject {
        bind(
            "attempt_row.subject",
            Value::Blob(subject.to_vec()),
            &mut condition,
            &mut bindings,
        );
    }
    if let Some(campaign) = query.campaign {
        bind(
            "attempt_row.campaign",
            Value::Text(campaign.as_str().to_owned()),
            &mut condition,
            &mut bindings,
        );
    }
    if let Some(attempt) = query.attempt {
        bind(
            "attempt_row.attempt",
            Value::Text(attempt.to_owned()),
            &mut condition,
            &mut bindings,
        );
    }
    if let Some(specification) = query.specification {
        bind(
            "coordinates.specification_digest",
            Value::Blob(specification.as_bytes().to_vec()),
            &mut condition,
            &mut bindings,
        );
    }
    if let Some(policy) = query.policy {
        bind(
            "coordinates.policy_digest",
            Value::Blob(policy.as_bytes().to_vec()),
            &mut condition,
            &mut bindings,
        );
    }
    Selection {
        matching,
        condition,
        bindings,
    }
}

/// The completeness statement of one query, for the query and its plan test.
pub(super) fn completeness_sql(query: &CoordinateQuery<'_>) -> (String, Vec<Value>) {
    let selection = select(query);
    (
        format!(
            "SELECT EXISTS (
                 SELECT 1 {}
                 JOIN main.committed_evidence AS sibling
                   ON sibling.attempt_id = ref.attempt_id
                 LEFT JOIN main.evidence_originals AS sibling_original
                   ON sibling_original.raw_digest = sibling.raw_digest
                 {}
                 AND sibling_original.raw_digest IS NULL
             )",
            selection.matching, selection.condition
        ),
        selection.bindings,
    )
}

/// The SQL statement of one query, for the query and its plan test.
pub(super) fn selection_sql(query: &CoordinateQuery<'_>) -> (String, Vec<Value>) {
    let selection = select(query);
    (
        format!(
            "SELECT ref.attempt_id, ref.raw_digest,
                    coordinates.specification_digest, coordinates.policy_digest,
                    EXISTS (
                        SELECT 1 FROM main.committed_evidence AS other
                        JOIN main.evidence_originals AS other_original
                          ON other_original.raw_digest = other.raw_digest
                        WHERE other.attempt_id = ref.attempt_id
                          AND other_original.semantic_digest <> (
                              SELECT own_original.semantic_digest
                                FROM main.evidence_originals AS own_original
                               WHERE own_original.raw_digest = ref.raw_digest
                          )
                    )
               {}{}
             ORDER BY ref.attempt_id, ref.raw_digest",
            selection.matching, selection.condition
        ),
        selection.bindings,
    )
}

/// Answers one query on a connection already inside a read transaction.
fn query_with_connection(
    connection: &Connection,
    query: &CoordinateQuery<'_>,
    limit: Option<NonZeroUsize>,
) -> Result<Vec<LocatedReference>, QueryError> {
    // The conflict flag describes a whole attempt, so every reference of
    // every matching reference's attempt must still resolve to its original
    // mapping. A missing mapping is unavailable metadata, not a classified
    // assertion.
    let (sql, bindings) = completeness_sql(query);
    let incomplete: bool =
        connection.query_row(&sql, params_from_iter(bindings.iter()), |row| row.get(0))?;
    if incomplete {
        return Err(IndexPublicationError::IncompleteReference.into());
    }
    let (mut sql, mut bindings) = selection_sql(query);
    if let Some(limit) = limit {
        sql.push_str(" LIMIT ?");
        bindings.push(Value::Integer((limit.get() + 1) as i64));
    }
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(bindings.iter()), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Vec<u8>>(1)?,
            row.get::<_, Option<Vec<u8>>>(2)?,
            row.get::<_, Option<Vec<u8>>>(3)?,
            row.get::<_, bool>(4)?,
        ))
    })?;
    let mut located = Vec::new();
    for row in rows {
        if limit.is_some_and(|limit| located.len() == limit.get()) {
            return Err(QueryError::LimitExceeded);
        }
        let (attempt, raw, specification, policy, conflicted) = row?;
        if raw.len() != 32 {
            return Err(QueryError::CorruptCoordinate);
        }
        let raw = raw.try_into().map_err(|_| QueryError::CorruptCoordinate)?;
        located.push(LocatedReference {
            attempt,
            raw: Sha256Digest::from_bytes(raw),
            specification: digest(specification)?,
            policy: digest(policy)?,
            conflicted,
        });
    }
    Ok(located)
}

/// Finds every committed reference whose exact coordinates satisfy the query.
///
/// Each condition is applied in SQL through a stored key or index, so no
/// evidence file is opened or parsed. The result keeps attempt and original
/// order, and each reference reports whether its attempt also holds a
/// contradicting normalized assertion. A reference published before
/// coordinates were recorded cannot satisfy a specification or policy
/// condition and reports both as `None` when returned without one. The
/// conflict flag describes a whole attempt, so the query fails as incomplete
/// metadata when any reference in the attempt of any matching reference lacks
/// its original mapping, even a sibling that the conditions themselves do not
/// match.
pub fn query_evidence(
    index: &mut StoreEvidenceIndex<'_>,
    query: &CoordinateQuery<'_>,
) -> Result<Vec<LocatedReference>, QueryError> {
    let _deadline = index.deadline.start(index.busy_budget().duration());
    query_existing(
        index.store,
        &index.database,
        &mut index.index.connection,
        query,
        None,
    )
}

impl ReadOnlyEvidenceIndex<'_> {
    /// Finds exact references through an already admitted read-only index.
    /// An overflow returns no partial results.
    pub fn query_evidence(
        &mut self,
        query: &CoordinateQuery<'_>,
        limit: NonZeroUsize,
    ) -> Result<Vec<LocatedReference>, QueryError> {
        if limit.get() > crate::MAX_EVIDENCE_READ {
            return Err(QueryError::LimitExceeded);
        }
        let _deadline = self.deadline.start(BusyBudget::ceiling().duration());
        query_existing(
            self.store,
            &self.database,
            &mut self.connection,
            query,
            Some(limit),
        )
    }
}

fn query_existing(
    store: &StoreRoots,
    database: &Stat,
    connection: &mut Connection,
    query: &CoordinateQuery<'_>,
    limit: Option<NonZeroUsize>,
) -> Result<Vec<LocatedReference>, QueryError> {
    check_current_database(store, database, connection)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
    verify_schema(&transaction).map_err(QueryError::from)?;
    let located = query_with_connection(&transaction, query, limit)?;
    check_current_database(store, database, &transaction)?;
    transaction.commit()?;
    Ok(located)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{StoreLocation, initialize_store_roots, open_read_only_store};
    use eqm_domain::CampaignId;
    use rusqlite::params;
    use std::error::Error;

    type BoxError = Box<dyn Error>;

    /// One reference of the synthetic history, as it was recorded.
    #[derive(Clone)]
    struct Record {
        subject: Vec<u8>,
        campaign: String,
        attempt: String,
        specification: Option<Sha256Digest>,
        policy: Option<Sha256Digest>,
        raw: Sha256Digest,
        semantic: Sha256Digest,
        run: String,
        seed: Vec<u8>,
        id: i64,
    }

    struct Input<'a> {
        subject: &'a [u8],
        campaign: &'a str,
        run: &'a str,
        attempt: &'a str,
        specification: Option<Sha256Digest>,
        policy: Option<Sha256Digest>,
        raw: &'a [u8],
        semantic: &'a [u8],
    }

    fn record(index: &mut StoreEvidenceIndex<'_>, input: &Input<'_>) -> Result<Record, BoxError> {
        let Input {
            subject,
            campaign,
            run,
            attempt,
            specification,
            policy,
            raw,
            semantic,
        } = *input;
        let connection = &index.index.connection;
        let subject = subject.to_vec();
        let semantic_seed = semantic;
        let raw = Sha256Digest::hash_content(raw);
        let semantic = Sha256Digest::hash_content(semantic_seed);
        connection.execute(
            "INSERT INTO main.execution_attempts
                 (subject, plan, campaign, run, logical_case, attempt)
             VALUES (?1, 'plan', ?2, ?3, 'case', ?4)
             ON CONFLICT DO NOTHING",
            params![subject, campaign, run, attempt],
        )?;
        let id: i64 = connection.query_row(
            "SELECT id FROM main.execution_attempts
              WHERE subject = ?1 AND campaign = ?2 AND run = ?3 AND attempt = ?4",
            params![subject, campaign, run, attempt],
            |row| row.get(0),
        )?;
        connection.execute(
            "INSERT INTO main.raw_objects VALUES (?1, 16) ON CONFLICT DO NOTHING",
            [raw.as_bytes().as_slice()],
        )?;
        connection.execute(
            "INSERT INTO main.semantic_objects VALUES (?1) ON CONFLICT DO NOTHING",
            [semantic.as_bytes().as_slice()],
        )?;
        connection.execute(
            "INSERT INTO main.evidence_originals VALUES (?1, ?2) ON CONFLICT DO NOTHING",
            params![raw.as_bytes().as_slice(), semantic.as_bytes().as_slice()],
        )?;
        connection.execute(
            "INSERT INTO main.committed_evidence VALUES (?1, ?2)",
            params![id, raw.as_bytes().as_slice()],
        )?;
        if let (Some(specification), Some(policy)) = (specification, policy) {
            connection.execute(
                "INSERT INTO main.evidence_coordinates VALUES (?1, ?2, ?3, ?4)",
                params![
                    id,
                    raw.as_bytes().as_slice(),
                    specification.as_bytes().as_slice(),
                    policy.as_bytes().as_slice()
                ],
            )?;
        }
        Ok(Record {
            subject,
            campaign: campaign.to_owned(),
            attempt: attempt.to_owned(),
            specification,
            policy,
            raw,
            semantic,
            run: run.to_owned(),
            seed: semantic_seed.to_vec(),
            id,
        })
    }

    fn full_scan<'a>(history: &[Record], query: &CoordinateQuery<'a>) -> Vec<LocatedReference> {
        let mut found: Vec<&Record> = history
            .iter()
            .filter(|held| {
                query
                    .subject
                    .is_none_or(|value| value == held.subject.as_slice())
                    && query
                        .specification
                        .is_none_or(|value| Some(value) == held.specification)
                    && query.policy.is_none_or(|value| Some(value) == held.policy)
                    && query
                        .campaign
                        .is_none_or(|value| value.as_str() == held.campaign)
                    && query.attempt.is_none_or(|value| value == held.attempt)
            })
            .collect();
        found.sort_unstable_by_key(|left| (left.id, left.raw));
        found
            .iter()
            .map(|held| LocatedReference {
                attempt: held.id,
                raw: held.raw,
                specification: held.specification,
                policy: held.policy,
                conflicted: history.iter().any(|other| {
                    other.id == held.id && other.raw != held.raw && other.semantic != held.semantic
                }),
            })
            .collect()
    }

    const SEEDS: [&str; 2] = ["a", "b"];

    fn digest(seed: &str) -> Sha256Digest {
        Sha256Digest::hash_content(seed.as_bytes())
    }

    /// Records every combination of two values per coordinate, then one
    /// contradicting assertion, one alternate encoding of the first assertion
    /// in its own attempt, and one reference without recorded coordinates.
    fn synthetic_history(index: &mut StoreEvidenceIndex<'_>) -> Result<Vec<Record>, BoxError> {
        let mut history = Vec::new();
        for subject in SEEDS {
            for campaign in SEEDS {
                for attempt in SEEDS {
                    for specification in SEEDS {
                        for policy in SEEDS {
                            let name = format!(
                                "subject.{subject} campaign.{campaign} attempt.{attempt} \
                                 specification.{specification} policy.{policy}"
                            );
                            history.push(record(
                                index,
                                &Input {
                                    subject: name.as_bytes(),
                                    campaign: &format!("campaign.{campaign}"),
                                    run: &format!("run.{name}"),
                                    attempt: &format!("attempt.{attempt}"),
                                    specification: Some(digest(&format!(
                                        "specification.{specification}"
                                    ))),
                                    policy: Some(digest(&format!("policy.{policy}"))),
                                    raw: name.as_bytes(),
                                    semantic: name.as_bytes(),
                                },
                            )?);
                        }
                    }
                }
            }
        }
        let base = history[0].clone();
        history.push(record(
            index,
            &Input {
                subject: &base.subject,
                campaign: &base.campaign,
                run: &base.run,
                attempt: &base.attempt,
                specification: base.specification,
                policy: Some(digest("policy.other")),
                raw: b"contradiction",
                semantic: b"contradiction",
            },
        )?);
        // A second original of the first assertion: not a contradiction.
        history.push(record(
            index,
            &Input {
                subject: &base.subject,
                campaign: &base.campaign,
                run: &base.run,
                attempt: &base.attempt,
                specification: base.specification,
                policy: base.policy,
                raw: b"alternate encoding",
                semantic: base.seed.as_slice(),
            },
        )?);
        // Another attempt holds two originals of one assertion and no
        // contradiction: neither reports a conflict.
        for raw in [b"encoding one", b"encoding two"] {
            history.push(record(
                index,
                &Input {
                    subject: &base.subject,
                    campaign: &base.campaign,
                    run: "run.encodings",
                    attempt: "attempt.encodings",
                    specification: base.specification,
                    policy: base.policy,
                    raw,
                    semantic: base.seed.as_slice(),
                },
            )?);
        }
        history.push(record(
            index,
            &Input {
                subject: &base.subject,
                campaign: &base.campaign,
                run: "run.before.coordinates",
                attempt: "attempt.before",
                specification: None,
                policy: None,
                raw: b"before coordinates",
                semantic: b"before coordinates",
            },
        )?);
        Ok(history)
    }

    #[test]
    fn read_only_evidence_index_preserves_absence_and_reads_committed_wal() -> Result<(), BoxError>
    {
        let fixture = tempfile::Builder::new()
            .prefix("inspection #%? ")
            .tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let location = || StoreLocation::Development {
            repository: &directory,
        };
        assert!(open_read_only_store(location())?.is_none());
        let store = initialize_store_roots(location())?;
        let read_roots = open_read_only_store(location())?.ok_or("existing read-only layout")?;
        let index_path = directory.join(".eqm/store/index");
        assert!(ReadOnlyEvidenceIndex::open(&read_roots)?.is_none());
        assert!(std::fs::read_dir(&index_path)?.next().is_none());

        let mut writer = StoreEvidenceIndex::open(&store)?;
        assert!(matches!(
            ReadOnlyEvidenceIndex::open(&read_roots),
            Err(IndexPublicationError::InitializationBusy)
        ));
        let history = synthetic_history(&mut writer)?;
        let query = CoordinateQuery::default();
        let expected = full_scan(&history, &query);
        let limit = NonZeroUsize::new(expected.len()).ok_or("synthetic result count")?;
        drop(writer);
        assert!(index_path.join("evidence.sqlite3-wal").metadata()?.len() > 0);

        let contents = || -> Result<std::collections::BTreeMap<_, _>, std::io::Error> {
            std::fs::read_dir(&index_path)?
                .map(|entry| {
                    let entry = entry?;
                    Ok((entry.file_name(), std::fs::read(entry.path())?))
                })
                .collect()
        };
        let before = contents()?;
        let mut reader = ReadOnlyEvidenceIndex::open(&read_roots)?.ok_or("existing index")?;
        assert!(matches!(
            reader.query_evidence(&query, NonZeroUsize::MIN),
            Err(QueryError::LimitExceeded)
        ));
        assert_eq!(reader.query_evidence(&query, limit)?, expected);
        assert!(matches!(
            StoreEvidenceIndex::open(&store),
            Err(IndexPublicationError::InitializationBusy)
        ));
        drop(reader);
        assert_eq!(before, contents()?);

        let shared_memory = index_path.join("evidence.sqlite3-shm");
        let held = directory.join("held-shared-memory");
        std::fs::rename(&shared_memory, &held)?;
        assert!(matches!(
            ReadOnlyEvidenceIndex::open(&read_roots),
            Err(IndexPublicationError::ReadOnlyWalUnavailable)
        ));
        assert!(!shared_memory.exists());
        std::fs::rename(held, &shared_memory)?;

        let mut writer = StoreEvidenceIndex::open(&store)?;
        assert!(
            writer
                .checkpoint(super::super::CheckpointMode::Truncate)?
                .complete()
        );
        drop(writer);
        let wal = index_path.join("evidence.sqlite3-wal");
        assert_eq!(wal.metadata()?.len(), 0);
        std::fs::remove_file(wal)?;
        std::fs::remove_file(shared_memory)?;
        let before = contents()?;
        let mut reader = ReadOnlyEvidenceIndex::open(&read_roots)?.ok_or("checkpointed index")?;
        assert_eq!(reader.query_evidence(&query, limit)?, expected);
        drop(reader);
        assert_eq!(before, contents()?);
        Ok(())
    }

    #[test]
    fn indexed_queries_equal_a_full_scan_over_a_synthetic_history() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let history = synthetic_history(&mut index)?;
        assert_eq!(history.len(), 37);

        let campaign = CampaignId::new("campaign.a")?;
        let first = CoordinateQuery {
            subject: Some(&history[0].subject),
            specification: history[0].specification,
            policy: history[0].policy,
            campaign: Some(&campaign),
            attempt: Some(history[0].attempt.as_str()),
        };
        // Every combination of present and absent conditions.
        for mask in 0..32 {
            let query = CoordinateQuery {
                subject: first.subject.filter(|_| mask & 1 != 0),
                specification: first.specification.filter(|_| mask & 2 != 0),
                policy: first.policy.filter(|_| mask & 4 != 0),
                campaign: first.campaign.filter(|_| mask & 8 != 0),
                attempt: first.attempt.filter(|_| mask & 16 != 0),
            };
            let expected = full_scan(&history, &query);
            let found = query_evidence(&mut index, &query)?;
            assert_eq!(found, expected, "query {query:?}");
        }
        // A coordinate no record holds finds nothing.
        let absent = CoordinateQuery {
            specification: Some(digest("specification.none")),
            ..first
        };
        assert!(query_evidence(&mut index, &absent)?.is_empty());
        // A reference without recorded coordinates is returned only without
        // a coordinate condition and reports both coordinates absent.
        let legacy = CoordinateQuery {
            attempt: Some("attempt.before"),
            ..Default::default()
        };
        let found = query_evidence(&mut index, &legacy)?;
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].specification(), found[0].policy()), (None, None));
        assert!(!found[0].conflicted());
        assert!(
            query_evidence(
                &mut index,
                &CoordinateQuery {
                    policy: Some(digest("policy.a")),
                    ..legacy
                }
            )?
            .is_empty()
        );
        // The attempt holding the contradiction reports a conflict on every
        // one of its references, including the alternate encoding; the same
        // coordinates under another subject report none.
        let narrow = CoordinateQuery {
            campaign: Some(&campaign),
            attempt: Some(history[0].attempt.as_str()),
            specification: history[0].specification,
            ..Default::default()
        };
        let found = query_evidence(&mut index, &narrow)?;
        assert_eq!(found, full_scan(&history, &narrow));
        let conflicted_id = history[0].id;
        for held in &found {
            assert_eq!(
                held.conflicted(),
                held.attempt() == conflicted_id,
                "reference {held:?}"
            );
        }
        assert_eq!(found.iter().filter(|held| held.conflicted()).count(), 3);
        // Six references match; the three in the contradicting attempt conflict.
        assert_eq!(found.len(), 6);
        // Two originals of one assertion alone are no contradiction.
        let encodings = CoordinateQuery {
            attempt: Some("attempt.encodings"),
            ..Default::default()
        };
        let found = query_evidence(&mut index, &encodings)?;
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|held| !held.conflicted()));
        Ok(())
    }

    #[test]
    fn every_condition_seeks_through_a_key_or_index() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let history = synthetic_history(&mut index)?;
        let campaign = CampaignId::new("campaign.a")?;
        let single = [
            CoordinateQuery {
                subject: Some(&history[0].subject),
                ..Default::default()
            },
            CoordinateQuery {
                campaign: Some(&campaign),
                ..Default::default()
            },
            CoordinateQuery {
                attempt: Some(history[0].attempt.as_str()),
                ..Default::default()
            },
            CoordinateQuery {
                specification: history[0].specification,
                ..Default::default()
            },
            CoordinateQuery {
                policy: history[0].policy,
                ..Default::default()
            },
        ];
        type PlanSql = fn(&CoordinateQuery<'_>) -> (String, Vec<Value>);
        let sought = [
            "attempt_row",
            "attempt_row",
            "attempt_row",
            "coordinates",
            "coordinates",
        ];
        // The result statement and the completeness statement that precedes it
        // must both seek on the table the condition names.
        for (statement_of, statements) in [
            (selection_sql as PlanSql, "result"),
            (completeness_sql as PlanSql, "completeness"),
        ] {
            for (query, sought) in single.iter().zip(sought) {
                let (sql, bindings) = statement_of(query);
                let mut statement = index
                    .index
                    .connection
                    .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                let plan = statement.query_map(params_from_iter(bindings.iter()), |row| {
                    row.get::<_, String>(3)
                })?;
                let mut details = Vec::new();
                for detail in plan {
                    details.push(detail?);
                }
                let marker = format!("SEARCH {sought} ");
                assert!(
                    details
                        .iter()
                        .any(|detail| detail.starts_with("SEARCH") && detail.contains(&marker)),
                    "{statements} statement for {query:?} does not seek {marker}: {details:?}"
                );
                assert!(
                    details.iter().all(|detail| {
                        !["ref", "attempt_row", "coordinates", "sibling", "other"]
                            .iter()
                            .any(|alias| detail.starts_with(&format!("SCAN {alias}")))
                    }),
                    "{statements} statement for {query:?} scans a table: {details:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn a_matching_reference_without_its_original_mapping_fails_the_query() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let history = synthetic_history(&mut index)?;
        let target = history[1].clone();
        index
            .index
            .connection
            .pragma_update(None, "foreign_keys", false)?;
        index.index.connection.execute(
            "DELETE FROM main.evidence_originals WHERE raw_digest = ?1",
            [target.raw.as_bytes().as_slice()],
        )?;
        index
            .index
            .connection
            .pragma_update(None, "foreign_keys", true)?;
        let campaign = CampaignId::new(target.campaign.as_str())?;
        // The lone attempt must not be reported as a contradiction.
        let lone = CoordinateQuery {
            attempt: Some(target.attempt.as_str()),
            ..Default::default()
        };
        assert!(matches!(
            query_evidence(&mut index, &lone),
            Err(QueryError::Index(
                IndexPublicationError::IncompleteReference
            ))
        ));
        // A query that matches it together with others fails as a whole.
        let wide = CoordinateQuery {
            campaign: Some(&campaign),
            ..Default::default()
        };
        assert!(matches!(
            query_evidence(&mut index, &wide),
            Err(QueryError::Index(
                IndexPublicationError::IncompleteReference
            ))
        ));
        // A query that does not match it is answered normally.
        let other = CoordinateQuery {
            policy: Some(digest("policy.none")),
            ..Default::default()
        };
        assert!(query_evidence(&mut index, &other)?.is_empty());
        Ok(())
    }

    #[test]
    fn an_unmapped_sibling_of_a_matching_attempt_fails_the_query() -> Result<(), BoxError> {
        let fixture = tempfile::tempdir()?;
        let directory = fixture.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &directory,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let history = synthetic_history(&mut index)?;
        // The contradicting reference itself loses its original mapping while
        // its siblings keep theirs. A query for the siblings' policy must not
        // report them as free of conflict: the attempt's status is
        // unavailable.
        let contradiction = history[32].clone();
        assert_eq!(
            Sha256Digest::hash_content(b"contradiction"),
            contradiction.semantic
        );
        index
            .index
            .connection
            .pragma_update(None, "foreign_keys", false)?;
        index.index.connection.execute(
            "DELETE FROM main.evidence_originals WHERE raw_digest = ?1",
            [contradiction.raw.as_bytes().as_slice()],
        )?;
        index
            .index
            .connection
            .pragma_update(None, "foreign_keys", true)?;
        let siblings = CoordinateQuery {
            policy: history[0].policy,
            ..Default::default()
        };
        assert!(matches!(
            query_evidence(&mut index, &siblings),
            Err(QueryError::Index(
                IndexPublicationError::IncompleteReference
            ))
        ));
        Ok(())
    }
}
