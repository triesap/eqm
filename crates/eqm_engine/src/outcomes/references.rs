//! Non-executable evidence comparisons over explicit supporting objects.

use super::{
    CampaignRetryCase, CampaignRetryError, CampaignRetryReason, CampaignRetryReport,
    EvidenceOutcome, aggregate_counts, assess_campaign_retry_history, complete_outcome_summary,
    complete_passing_cases,
};
use crate::{
    CompleteCoverageExpectation, CompleteEvidenceCandidate, ObligationKey, ReleaseSubject,
    RequiredUniverse, VerificationObject, conformance::supporting_subject,
};
use eqm_domain::{
    DimensionId, EvidenceKind, EvidencePayload, EvidenceResult, EvidenceScopeSubject,
    EvidenceSelector, EvidenceSubject, FactValue, Inventory, InventoryCompleteness, LogicalCaseId,
    PositiveCount, ProviderId, ReleaseRecord, RuntimeFactsSnapshot, SelectorText, Sha256Digest,
    SurfaceId, UtcInstant,
};
use std::collections::{BTreeMap, BTreeSet};

/// Explicit typed comparison for a frozen logical case. Supplied values are
/// comparison inputs and do not establish protected authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReferenceExpectation {
    /// Require presence or absence of an exact inventory entry.
    Inventory {
        /// Entry kind and key.
        entry: (SelectorText, SelectorText),
        /// Expected entry presence.
        present: bool,
        /// Optional exact attribute and value for a present entry.
        attribute: Option<(SelectorText, FactValue)>,
    },
    /// Require an exact typed runtime fact from the selected provider.
    Runtime {
        /// Authored inventory selector record type explicitly mapped to this fact.
        record_type: SelectorText,
        /// Selected runtime provider.
        provider: ProviderId,
        /// Surface, dimension and fact key.
        fact: (SurfaceId, DimensionId, SelectorText),
        /// Authored expected value.
        value: FactValue,
    },
    /// Require the exact release tuple.
    Release(ReleaseSubject),
}

impl ReferenceExpectation {
    /// Returns the evidence kind to which this comparison applies.
    #[must_use]
    pub const fn kind(&self) -> EvidenceKind {
        match self {
            Self::Inventory { .. } => EvidenceKind::StaticInventory,
            Self::Runtime { .. } => EvidenceKind::RuntimeSnapshot,
            Self::Release(_) => EvidenceKind::ReleaseRecord,
        }
    }

    fn agrees_with_selector(&self, selector: Option<&EvidenceSelector>) -> bool {
        match (self, selector) {
            (_, None) => true,
            (
                Self::Inventory {
                    entry,
                    present,
                    attribute,
                },
                Some(EvidenceSelector::Inventory {
                    record_type,
                    key,
                    value,
                }),
            ) => {
                &entry.0 == record_type
                    && &entry.1 == key
                    && (*present || attribute.is_none())
                    && value.as_ref().is_none_or(|expected| {
                        attribute
                            .as_ref()
                            .is_some_and(|(_, value)| scalar_matches(value, expected))
                    })
            }
            (
                Self::Runtime {
                    record_type,
                    fact,
                    value,
                    ..
                },
                Some(EvidenceSelector::Inventory {
                    record_type: selected_type,
                    key,
                    value: selected_value,
                }),
            ) => {
                record_type == selected_type
                    && &fact.2 == key
                    && selected_value
                        .as_ref()
                        .is_none_or(|expected| scalar_matches(value, expected))
            }
            (Self::Release(subject), Some(EvidenceSelector::Release { channel })) => {
                subject.channel == *channel
            }
            _ => false,
        }
    }
}

fn scalar_matches(value: &FactValue, expected: &SelectorText) -> bool {
    match value {
        FactValue::Boolean(value) => expected.as_str() == if *value { "true" } else { "false" },
        FactValue::Integer(value) => expected.as_str() == value.to_string(),
        FactValue::Symbol(value) => expected.as_str() == value.as_str(),
        FactValue::Text(value) => expected == value,
    }
}

/// Supplied referenced object claims, indexed by their respective payload digests.
/// Membership does not establish integrity, eligibility or independent verification.
#[derive(Debug, Default)]
pub struct ReferenceObjects<'a> {
    /// Inventory claims.
    pub inventories: BTreeMap<Sha256Digest, &'a Inventory>,
    /// Runtime-facts claims.
    pub runtime: BTreeMap<Sha256Digest, &'a RuntimeFactsSnapshot>,
    /// Release-record claims.
    pub releases: BTreeMap<Sha256Digest, &'a ReleaseRecord>,
}

/// Interpretation of one exact matched assertion.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ReferenceComparison {
    /// No explicit comparison was provided for the selected case.
    MissingExpectation,
    /// Payload counts are malformed.
    InvalidCounts,
    /// The payload reported a failing count.
    FailedCount,
    /// Zero, skipped, filtered or quarantined selections prevent a match.
    IncompleteCounts,
    /// No supporting object was supplied for the reference.
    MissingObject,
    /// The reference or object identity differs from the surrounding exact context.
    IdentityMismatch,
    /// Inventory completeness was not established even as a claim.
    IncompleteInventory,
    /// Supporting observation is outside its applicable time interval.
    IneligibleTime,
    /// The requested runtime fact is absent.
    MissingFact,
    /// The supplied observation differs from the expectation.
    Mismatch,
    /// Claims agree; independent verification is still required.
    Match,
}

impl ReferenceComparison {
    fn outcome(self) -> EvidenceOutcome {
        match self {
            Self::Match => EvidenceOutcome::Satisfied,
            Self::FailedCount | Self::Mismatch => EvidenceOutcome::Failed,
            Self::IncompleteCounts | Self::MissingObject | Self::MissingFact => {
                EvidenceOutcome::Missing
            }
            Self::MissingExpectation
            | Self::InvalidCounts
            | Self::IdentityMismatch
            | Self::IncompleteInventory
            | Self::IneligibleTime => EvidenceOutcome::Unknown,
        }
    }
}

/// Invalid frozen context or incompatible kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReferenceSelectionError {
    /// Complete frozen context and assertion history could not be built.
    History(CampaignRetryError),
    /// An unsupported kind or an incompatible comparison was supplied.
    Kind,
    /// An authored selector disagrees or has no exact typed mapping.
    Selector,
}

impl std::fmt::Display for ReferenceSelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "reference selection rejected: {self:?}")
    }
}

impl std::error::Error for ReferenceSelectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::History(error) => Some(error),
            Self::Kind | Self::Selector => None,
        }
    }
}

/// Structural selection and supporting-object interpretation. Claim matches
/// carry no independently verified fact or acceptance credit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReferenceSelectionReport<'a> {
    evaluated_at: UtcInstant,
    /// Frozen selection, constraints, rejected inputs and immutable history.
    history: CampaignRetryReport<'a>,
    /// All contributing comparison results, grouped by exact subject and case.
    comparisons: BTreeMap<CampaignRetryCase, BTreeSet<ReferenceComparison>>,
    /// Distinct fully matched claim units, bounded to one for a release.
    matched_units: usize,
    /// Conjunctive claim outcome under the actual frozen minimum.
    outcome: EvidenceOutcome,
}

impl<'a> ReferenceSelectionReport<'a> {
    /// Exact instant at which supporting-object eligibility was evaluated.
    #[must_use]
    pub const fn evaluated_at(&self) -> UtcInstant {
        self.evaluated_at
    }

    /// Frozen selection, constraints, rejected inputs and immutable history.
    #[must_use]
    pub const fn history(&self) -> &CampaignRetryReport<'a> {
        &self.history
    }

    /// All contributing comparisons by exact subject and case.
    #[must_use]
    pub const fn comparisons(&self) -> &BTreeMap<CampaignRetryCase, BTreeSet<ReferenceComparison>> {
        &self.comparisons
    }

    /// Distinct fully matched claim units.
    #[must_use]
    pub const fn matched_units(&self) -> usize {
        self.matched_units
    }

    /// Conjunctive interpretation of the claims.
    #[must_use]
    pub const fn outcome(&self) -> EvidenceOutcome {
        self.outcome
    }

    /// Matched assertions always require independent fact, reference and trust checks.
    #[must_use]
    pub fn acceptance(&self) -> EvidenceOutcome {
        if self.comparisons.is_empty() {
            EvidenceOutcome::Missing
        } else {
            EvidenceOutcome::Unknown
        }
    }
}

fn count_comparison(result: &EvidenceResult) -> Option<ReferenceComparison> {
    use ReferenceComparison::*;
    let counts = match result.payload() {
        EvidencePayload::StaticInventory { counts, .. }
        | EvidencePayload::RuntimeSnapshot { counts, .. } => *counts,
        _ => return None,
    };
    match aggregate_counts(counts, PositiveCount::ONE) {
        EvidenceOutcome::Satisfied => None,
        EvidenceOutcome::Failed => Some(FailedCount),
        EvidenceOutcome::Missing => Some(IncompleteCounts),
        _ => Some(InvalidCounts),
    }
}

fn compare(
    result: &EvidenceResult,
    expectation: &ReferenceExpectation,
    objects: &ReferenceObjects<'_>,
    evaluated_at: UtcInstant,
    grouped_release: Option<(&ObligationKey, &EvidenceSubject)>,
) -> Result<ReferenceComparison, ReferenceSelectionError> {
    use ReferenceComparison::*;
    Ok(match (result.payload(), expectation) {
        (
            EvidencePayload::StaticInventory {
                inventory_digest, ..
            },
            ReferenceExpectation::Inventory {
                entry,
                present,
                attribute,
            },
        ) => {
            let Some(inventory) = objects.inventories.get(inventory_digest) else {
                return Ok(MissingObject);
            };
            if inventory.inventory_digest() != *inventory_digest
                || inventory.subject() != result.subject()
                || inventory.target() != result.target()
                || Some(inventory.adapter_digest()) != result.adapter_digest()
            {
                IdentityMismatch
            } else if inventory.generated_at() > evaluated_at
                || inventory.generated_at() > result.observed_at()
            {
                IneligibleTime
            } else if inventory.completeness() != InventoryCompleteness::Complete {
                IncompleteInventory
            } else {
                match inventory.entries().get(entry) {
                    Some(entry) if *present => match attribute {
                        None => Match,
                        Some((key, value)) if entry.attributes().get(key) == Some(value) => Match,
                        Some(_) => Mismatch,
                    },
                    None if !present => Match,
                    _ => Mismatch,
                }
            }
        }
        (
            EvidencePayload::RuntimeSnapshot {
                runtime_facts_digest,
                ..
            },
            ReferenceExpectation::Runtime {
                provider,
                fact,
                value,
                ..
            },
        ) => {
            if Some(*runtime_facts_digest) != result.runtime_facts_digest() {
                return Ok(IdentityMismatch);
            }
            let Some(snapshot) = objects.runtime.get(runtime_facts_digest) else {
                return Ok(MissingObject);
            };
            let projected = grouped_release.map(|(coordinate, candidate)| {
                supporting_subject(
                    &VerificationObject::Runtime(*runtime_facts_digest),
                    coordinate,
                    result.subject(),
                    result.target(),
                    true,
                    Some(candidate),
                )
            });
            let subject = projected.as_ref().unwrap_or(result.subject());
            if snapshot.facts_digest() != *runtime_facts_digest
                || snapshot.subject() != subject
                || snapshot.target() != result.target()
                || snapshot.profile_values() != result.profile_values()
                || snapshot.provider() != provider
            {
                IdentityMismatch
            } else if !snapshot.is_fresh_at(evaluated_at)
                || !snapshot.is_fresh_at(result.observed_at())
            {
                IneligibleTime
            } else {
                match snapshot.facts().get(fact) {
                    Some(fact) if fact.value() == value => Match,
                    Some(_) => Mismatch,
                    None => MissingFact,
                }
            }
        }
        (
            EvidencePayload::ReleaseRecord {
                release_record_digest,
            },
            ReferenceExpectation::Release(expected),
        ) => {
            if Some(*release_record_digest) != result.release_record_digest() {
                return Ok(IdentityMismatch);
            }
            let Some(record) = objects.releases.get(release_record_digest) else {
                return Ok(MissingObject);
            };
            let projected = grouped_release.map(|(coordinate, candidate)| {
                supporting_subject(
                    &VerificationObject::Release(*release_record_digest),
                    coordinate,
                    result.subject(),
                    result.target(),
                    true,
                    Some(candidate),
                )
            });
            let subject = projected.as_ref().unwrap_or(result.subject());
            let (target, build_matches) = match projected.as_ref().map(EvidenceSubject::scope) {
                Some(EvidenceScopeSubject::Target(target)) => (
                    target,
                    subject.build_id().map(SelectorText::as_str)
                        == Some(record.build_number().as_str()),
                ),
                _ => (result.target(), true),
            };
            if record.record_digest() != *release_record_digest
                || record.target() != target
                || record.source_commit() != subject.source_commit()
                || Some(record.artifact_digest()) != subject.artifact_digest()
                || !build_matches
                || ReleaseSubject::from(*record) != *expected
            {
                IdentityMismatch
            } else if record.released_at() > evaluated_at
                || record.released_at() > result.observed_at()
            {
                IneligibleTime
            } else {
                Match
            }
        }
        _ => return Err(ReferenceSelectionError::Kind),
    })
}

/// Interpret non-executable payloads using exact frozen selections and supplied
/// typed objects. This function performs no lookup effects or trust verification.
pub fn assess_reference_selections<'a>(
    universe: &RequiredUniverse,
    expected: &[CompleteCoverageExpectation],
    candidates: &[CompleteEvidenceCandidate<'a>],
    comparisons_by_case: &BTreeMap<LogicalCaseId, ReferenceExpectation>,
    objects: &ReferenceObjects<'_>,
    evaluated_at: UtcInstant,
) -> Result<ReferenceSelectionReport<'a>, ReferenceSelectionError> {
    assess_reference_selections_with_release(
        universe,
        expected,
        candidates,
        comparisons_by_case,
        objects,
        evaluated_at,
        None,
    )
}

/// Compares references using the same target-scoped supporting subjects as
/// mandatory grouped release verification. The caller checks candidate authority.
pub fn assess_reference_selections_with_release<'a>(
    universe: &RequiredUniverse,
    expected: &[CompleteCoverageExpectation],
    candidates: &[CompleteEvidenceCandidate<'a>],
    comparisons_by_case: &BTreeMap<LogicalCaseId, ReferenceExpectation>,
    objects: &ReferenceObjects<'_>,
    evaluated_at: UtcInstant,
    release_candidate: Option<&EvidenceSubject>,
) -> Result<ReferenceSelectionReport<'a>, ReferenceSelectionError> {
    let history = assess_campaign_retry_history(universe, expected, candidates)
        .map_err(ReferenceSelectionError::History)?;
    let kind = expected[0].selection.kind();
    if !matches!(
        kind,
        EvidenceKind::StaticInventory | EvidenceKind::RuntimeSnapshot | EvidenceKind::ReleaseRecord
    ) || expected
        .iter()
        .any(|source| source.selection.kind() != kind)
    {
        return Err(ReferenceSelectionError::Kind);
    }
    for source in expected {
        let selection = &source.selection;
        let binding = &universe.context.graph.bindings()[&selection.source().binding];
        let specification = &binding.evidence()[&selection.source().specification];
        for case in selection.selected() {
            if let Some(expectation) = comparisons_by_case.get(case) {
                if expectation.kind() != kind {
                    return Err(ReferenceSelectionError::Kind);
                }
                if !expectation.agrees_with_selector(specification.selector()) {
                    return Err(ReferenceSelectionError::Selector);
                }
            }
        }
    }
    let mut comparisons = BTreeMap::new();
    let grouped_release = expected[0]
        .subjects
        .as_ref()
        .and(release_candidate)
        .map(|candidate| (&expected[0].coordinate, candidate));
    let mut states = Vec::new();
    let mut by_case: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (case, case_history) in history.histories() {
        let mut checks = BTreeSet::new();
        let mut outcomes = Vec::new();
        if let Some(expectation) = comparisons_by_case.get(&case.logical_case) {
            for result in case_history.attempts().values().flat_map(BTreeMap::values) {
                let object = compare(result, expectation, objects, evaluated_at, grouped_release)?;
                checks.insert(object);
                let count = count_comparison(result);
                checks.extend(count);
                let outcome = match (object, count) {
                    (_, Some(ReferenceComparison::InvalidCounts)) => EvidenceOutcome::Unknown,
                    (ReferenceComparison::Match, Some(count)) => count.outcome(),
                    _ => object.outcome(),
                };
                outcomes.push(outcome);
            }
        } else {
            checks.insert(ReferenceComparison::MissingExpectation);
            outcomes.push(EvidenceOutcome::Unknown);
        }
        let conflict = case_history
            .reasons()
            .contains(&CampaignRetryReason::ImmutableConflict);
        let unstable = outcomes.contains(&EvidenceOutcome::Satisfied)
            && outcomes.contains(&EvidenceOutcome::Failed);
        let state = complete_outcome_summary(&outcomes, conflict, false, false);
        let state = if unstable && state != EvidenceOutcome::Unknown {
            EvidenceOutcome::Unstable
        } else {
            state
        };
        states.push(state);
        by_case
            .entry(case.logical_case.clone())
            .or_default()
            .push(state);
        comparisons.insert(case.clone(), checks);
    }
    let passing = complete_passing_cases(&history, by_case);
    let mut inventory_units = BTreeSet::new();
    let mut runtime_units = BTreeSet::new();
    let mut release_unit = false;
    for case in &passing {
        match &comparisons_by_case[case] {
            ReferenceExpectation::Inventory { entry, .. } => {
                inventory_units.insert(entry);
            }
            ReferenceExpectation::Runtime { fact, .. } => {
                runtime_units.insert(fact);
            }
            ReferenceExpectation::Release(_) => release_unit = true,
        }
    }
    let matched_units = inventory_units.len() + runtime_units.len() + usize::from(release_unit);
    let outcome = complete_outcome_summary(
        &states,
        history
            .reasons()
            .contains(&CampaignRetryReason::ImmutableConflict),
        history.source_cases().values().any(BTreeSet::is_empty),
        (matched_units as u64) < history.constraints().effective_minimum().get(),
    );
    Ok(ReferenceSelectionReport {
        evaluated_at,
        history,
        comparisons,
        matched_units,
        outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use eqm_domain::*;
    use std::error::Error;

    fn assertion(
        kind: EvidenceKind,
        payload: EvidencePayload,
    ) -> Result<EvidenceResult, Box<dyn Error>> {
        let digest = Sha256Digest::hash_content(b"reference fixture");
        let target = TargetId::new("web")?;
        Ok(EvidenceResult::new(
            digest,
            EvidenceSubject::new(
                "https://example.test/product".parse()?,
                digest,
                EvidenceScopeSubject::Target(target.clone()),
                "a".repeat(40).parse()?,
                Some(SelectorText::new("build-42")?),
                Some(digest),
                digest,
            ),
            target,
            "account.create.signup.identifier".parse()?,
            vec!["account.create.signup.identifier#email_default".parse()?],
            vec![Facet::Behavior],
            kind,
            digest,
            digest,
            digest,
            digest,
            None,
            (kind == EvidenceKind::StaticInventory).then_some(digest),
            (kind == EvidenceKind::RuntimeSnapshot).then_some(digest),
            (kind == EvidenceKind::ReleaseRecord).then_some(digest),
            vec![],
            "producer://local/fixture/reference".parse()?,
            TrustLevel::UntrustedLocal,
            "2026-01-02T04:00:00Z".parse()?,
            payload,
            vec![],
            digest,
            Extensions::default(),
        )?)
    }

    #[test]
    fn inventory_counts_completeness_predicate_and_subject_are_independent()
    -> Result<(), Box<dyn Error>> {
        let digest = Sha256Digest::hash_content(b"reference fixture");
        let at = "2026-01-02T04:00:00Z".parse()?;
        let entry = (SelectorText::new("component")?, SelectorText::new("login")?);
        let expectation = ReferenceExpectation::Inventory {
            entry: entry.clone(),
            present: true,
            attribute: None,
        };
        let present = InventoryEntry::new(entry.0, entry.1, vec![], "src/login.rs".parse()?)?;
        let failed = EvidenceCounts::new(1, 0, 1, 0, 0, 0)?;
        let passed = EvidenceCounts::new(1, 1, 0, 0, 0, 0)?;
        let result = |counts| {
            assertion(
                EvidenceKind::StaticInventory,
                EvidencePayload::StaticInventory {
                    inventory_digest: digest,
                    counts,
                },
            )
        };
        let assertion = result(passed)?;
        let foreign = EvidenceSubject::new(
            assertion.subject().repository().clone(),
            digest,
            assertion.subject().scope().clone(),
            "b".repeat(40).parse()?,
            assertion.subject().build_id().cloned(),
            Some(digest),
            digest,
        );
        for (subject, completeness, entries, counts, comparison) in [
            (
                assertion.subject(),
                InventoryCompleteness::Complete,
                vec![present.clone()],
                passed,
                ReferenceComparison::Match,
            ),
            (
                assertion.subject(),
                InventoryCompleteness::Complete,
                vec![],
                passed,
                ReferenceComparison::Mismatch,
            ),
            (
                assertion.subject(),
                InventoryCompleteness::Partial,
                vec![present.clone()],
                passed,
                ReferenceComparison::IncompleteInventory,
            ),
            (
                &foreign,
                InventoryCompleteness::Complete,
                vec![present.clone()],
                passed,
                ReferenceComparison::IdentityMismatch,
            ),
            (
                assertion.subject(),
                InventoryCompleteness::Complete,
                vec![present],
                failed,
                ReferenceComparison::Match,
            ),
        ] {
            let inventory = Inventory::new(
                AdapterId::new("adapter.fixture")?,
                digest,
                subject.clone(),
                assertion.target().clone(),
                at,
                completeness,
                entries,
                vec![],
                digest,
            )?;
            let objects = ReferenceObjects {
                inventories: BTreeMap::from([(digest, &inventory)]),
                ..ReferenceObjects::default()
            };
            assert_eq!(
                compare(&result(counts)?, &expectation, &objects, at, None)?,
                comparison
            );
            assert_eq!(
                count_comparison(&result(counts)?),
                (counts == failed).then_some(ReferenceComparison::FailedCount)
            );
        }
        Ok(())
    }

    #[test]
    fn runtime_requires_actual_matching_fact_and_current_snapshot() -> Result<(), Box<dyn Error>> {
        let digest = Sha256Digest::hash_content(b"reference fixture");
        let at = "2026-01-02T04:00:00Z".parse()?;
        let expiry = "2026-01-02T05:00:00Z".parse()?;
        let provider = ProviderId::new("provider.fixture")?;
        let fact = (
            SurfaceId::new("account.create.signup.identifier")?,
            DimensionId::new("region")?,
            SelectorText::new("enabled")?,
        );
        let expected = ReferenceExpectation::Runtime {
            record_type: SelectorText::new("exposure")?,
            provider: provider.clone(),
            fact: fact.clone(),
            value: FactValue::Boolean(true),
        };
        let result = assertion(
            EvidenceKind::RuntimeSnapshot,
            EvidencePayload::RuntimeSnapshot {
                runtime_facts_digest: digest,
                counts: EvidenceCounts::new(1, 1, 0, 0, 0, 0)?,
            },
        )?;
        for (value, evaluated_at, comparison) in [
            (Some(true), at, ReferenceComparison::Match),
            (Some(false), at, ReferenceComparison::Mismatch),
            (None, at, ReferenceComparison::MissingFact),
            (Some(true), expiry, ReferenceComparison::IneligibleTime),
        ] {
            let snapshot = RuntimeFactsSnapshot::new(
                provider.clone(),
                result.subject().clone(),
                result.target().clone(),
                vec![],
                at,
                expiry,
                value
                    .map(|value| {
                        RuntimeFact::new(
                            fact.0.clone(),
                            fact.1.clone(),
                            fact.2.clone(),
                            FactValue::Boolean(value),
                        )
                    })
                    .into_iter()
                    .collect(),
                "producer://runtime/fixture/snapshot".parse()?,
                TrustLevel::SignedCi,
                digest,
            )?;
            let objects = ReferenceObjects {
                runtime: BTreeMap::from([(digest, &snapshot)]),
                ..ReferenceObjects::default()
            };
            assert_eq!(
                compare(&result, &expected, &objects, evaluated_at, None)?,
                comparison
            );
        }
        Ok(())
    }

    #[test]
    fn release_requires_the_exact_record_and_artifact() -> Result<(), Box<dyn Error>> {
        let digest = Sha256Digest::hash_content(b"reference fixture");
        let at = "2026-01-02T04:00:00Z".parse()?;
        let result = assertion(
            EvidenceKind::ReleaseRecord,
            EvidencePayload::ReleaseRecord {
                release_record_digest: digest,
            },
        )?;
        let record = |artifact| {
            Ok::<_, Box<dyn Error>>(ReleaseRecord::new(
                result.target().clone(),
                AppVersion::new("1.2.3")?,
                BuildNumber::new("42")?,
                result.subject().source_commit().clone(),
                artifact,
                ReleaseChannel::Production,
                at,
                "producer://release/fixture/build-42".parse()?,
                TrustLevel::SignedCi,
                digest,
            ))
        };
        let matching = record(digest)?;
        let foreign = record(Sha256Digest::hash_content(b"foreign artifact"))?;
        let expectation = ReferenceExpectation::Release(ReleaseSubject::from(&matching));
        for (record, comparison) in [
            (None, ReferenceComparison::MissingObject),
            (Some(&matching), ReferenceComparison::Match),
            (Some(&foreign), ReferenceComparison::IdentityMismatch),
        ] {
            let objects = ReferenceObjects {
                releases: record.map(|record| (digest, record)).into_iter().collect(),
                ..ReferenceObjects::default()
            };
            assert_eq!(
                compare(&result, &expectation, &objects, at, None)?,
                comparison
            );
        }
        assert_eq!(
            super::super::aggregate_evidence_outcomes(&[result.payload()], PositiveCount::ONE),
            EvidenceOutcome::Unknown
        );
        Ok(())
    }
}
