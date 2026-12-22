//! Compares authored exposure to the exact verified release observation.

use super::{PreparedReleaseCandidate, ReleaseSnapshot};
use crate::{PreparedObligationIdentities, PreparedObligations, ProtectedPreparationError};
use eqm_domain::{IntendedExposureState, RouteSelector, SurfaceId, TargetId, UnitId, UtcInstant};
use eqm_engine::{
    ExpectedExposure, ExposureComparison, FinalizedWorkspaceGraph, ObservedExposure, ReleaseCheck,
    TruthValue, compare_exposure, evaluate_applicability,
};
use eqm_protocol::{FactValueDto, ProfileValueDto, RuntimeFactsDto};
use std::collections::BTreeMap;
use std::error::Error;

/// Exact authored exposure and the unit that owns its matrix row.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ReleaseExposureCoordinate {
    /// Authored implementation unit.
    pub unit: UnitId,
    /// Exact exposed surface.
    pub surface: SurfaceId,
    /// Exact authored route when the declaration is route-specific.
    pub route: Option<RouteSelector>,
}

impl ReleaseExposureCoordinate {
    fn fact_key(&self) -> (&str, &str, &str) {
        self.route.as_ref().map_or(
            (self.surface.as_str(), "availability", "enabled"),
            |route| (self.surface.as_str(), "route", route.as_str()),
        )
    }
}

/// Why an exposure comparison did not establish a match.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseExposureReason {
    /// There is no applicable authored release exposure for the selected target.
    NoExpectation,
    /// Protected profile values do not resolve the declaration.
    UnknownApplicability,
    /// Applicable declarations disagree for the same observation.
    ConflictingIntent,
    /// No exact observation was supplied.
    MissingObservation,
    /// More than one exact observation was selected.
    AmbiguousObservation,
    /// The observation is past its exact expiry.
    ExpiredObservation,
    /// The observation is dated after the evaluation instant.
    FutureObservation,
    /// The observation lacks independent verification at the release trust floor.
    UnverifiedObservation,
    /// Source, target, or profile does not match the prepared candidate.
    ForeignContext,
    /// The independently verified observation omitted the exact fact.
    MissingFact,
    /// The exact fact has a type other than Boolean.
    WrongFactType,
    /// A required exposure was explicitly disabled.
    RequiredDisabled,
    /// A prohibited exposure was explicitly enabled.
    ProhibitedEnabled,
}

impl ReleaseExposureReason {
    /// True only for an independently established contradiction.
    #[must_use]
    pub const fn is_mismatch(self) -> bool {
        matches!(self, Self::RequiredDisabled | Self::ProhibitedEnabled)
    }

    /// A bounded diagnostic without untrusted runtime values.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::NoExpectation => "No applicable authored release exposure is available.",
            Self::UnknownApplicability => {
                "The protected profile does not resolve exposure applicability."
            }
            Self::ConflictingIntent => "Applicable authored exposure declarations disagree.",
            Self::MissingObservation => "No exact candidate runtime observation is available.",
            Self::AmbiguousObservation => "Several runtime observations match the candidate.",
            Self::ExpiredObservation => "The exact runtime observation has expired.",
            Self::FutureObservation => "The runtime observation postdates the evaluation instant.",
            Self::UnverifiedObservation => {
                "The runtime observation lacks independent signed CI verification."
            }
            Self::ForeignContext => {
                "Runtime exposure requires the exact current candidate and selected profiles."
            }
            Self::MissingFact => "The verified observation omits the required exposure fact.",
            Self::WrongFactType => "The verified exposure fact must contain a Boolean.",
            Self::RequiredDisabled => "The verified runtime disabled a required exposure.",
            Self::ProhibitedEnabled => "The verified runtime enabled a prohibited exposure.",
        }
    }
}

/// One condition retained for a release report and its corresponding matrix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseExposureFinding {
    /// Authored coordinate, absent when no exposure declarations apply.
    pub coordinate: Option<ReleaseExposureCoordinate>,
    /// Independent comparison reason.
    pub reason: ReleaseExposureReason,
}

/// Complete candidate exposure comparison prepared before display filtering.
pub struct ReleaseExposure {
    status: ReleaseCheck,
    by_unit: BTreeMap<UnitId, ReleaseCheck>,
    findings: Vec<ReleaseExposureFinding>,
    runtime_matches_context: bool,
}

impl ReleaseExposure {
    /// Returns the outcome over the full authored denominator.
    #[must_use]
    pub const fn status(&self) -> ReleaseCheck {
        self.status
    }

    /// Returns each unit's outcome over all of its authored coordinates.
    #[must_use]
    pub const fn unit_statuses(&self) -> &BTreeMap<UnitId, ReleaseCheck> {
        &self.by_unit
    }

    /// Returns the checked comparison reasons, including contradictions masked by unknowns.
    #[must_use]
    pub fn findings(&self) -> &[ReleaseExposureFinding] {
        &self.findings
    }

    /// Returns whether the retained runtime input is current at the release trust floor.
    #[must_use]
    pub const fn runtime_matches_context(&self) -> bool {
        self.runtime_matches_context
    }
}

impl PreparedReleaseCandidate<'_> {
    /// Compares verified candidate runtime facts against the protected graph's
    /// authored declarations and exact profile applicability.
    pub fn evaluate_exposure(
        &self,
        prepared: &PreparedObligations<'_>,
        identities: &PreparedObligationIdentities,
        snapshot: &ReleaseSnapshot,
    ) -> Result<ReleaseExposure, Box<dyn Error>> {
        if !snapshot.matches(self, identities)
            || prepared.evaluator_receipt().map(|receipt| receipt.digest())
                != identities.evaluator_receipt()
        {
            return Err(ProtectedPreparationError::CandidateMismatch.into());
        }
        let target = self.record.target();
        let profiles = crate::evaluation::local_acquisition_profiles(prepared.selection())?;
        let runtime = runtime_context(snapshot, target, &profiles);
        evaluate_authored_exposure(self.workspace.finalized(), prepared, target, runtime)
    }
}

pub(super) fn evaluate_authored_exposure(
    graph: &FinalizedWorkspaceGraph,
    prepared: &PreparedObligations<'_>,
    target: &TargetId,
    runtime: Result<&RuntimeFactsDto, ReleaseExposureReason>,
) -> Result<ReleaseExposure, Box<dyn Error>> {
    let mut declarations = BTreeMap::<_, _>::new();
    for binding in graph.graph().bindings().values() {
        if binding.target() != target {
            continue;
        }
        for exposure in binding.exposures() {
            let applicable =
                evaluate_applicability(exposure.applicability(), prepared.applicability())?;
            if applicable == TruthValue::False {
                continue;
            }
            let coordinate = ReleaseExposureCoordinate {
                unit: binding.unit().clone(),
                surface: exposure.surface().clone(),
                route: exposure.route().cloned(),
            };
            let expectation = Declaration {
                unknown: applicable == TruthValue::Unknown,
                required: applicable == TruthValue::True
                    && exposure.state() == IntendedExposureState::Required,
                prohibited: applicable == TruthValue::True
                    && exposure.state() == IntendedExposureState::Prohibited,
            };
            declarations
                .entry(coordinate)
                .and_modify(|current: &mut Declaration| current.merge(expectation))
                .or_insert(expectation);
        }
    }
    Ok(compare_declarations(declarations, runtime))
}

fn runtime_context<'a>(
    snapshot: &'a ReleaseSnapshot,
    target: &TargetId,
    profiles: &[ProfileValueDto],
) -> Result<&'a RuntimeFactsDto, ReleaseExposureReason> {
    let candidate = snapshot.runtime_observation()?;
    if !snapshot.current_source()
        || candidate.target != target.as_str()
        || candidate.profile_values != profiles
    {
        return Err(ReleaseExposureReason::ForeignContext);
    }
    Ok(candidate)
}

pub(super) fn runtime_time(
    value: &RuntimeFactsDto,
    now: UtcInstant,
) -> Result<Option<ReleaseExposureReason>, eqm_domain::TimeParseError> {
    let observed = value.observed_at.parse::<UtcInstant>()?;
    let expires = value.expires_at.parse::<UtcInstant>()?;
    Ok(if observed > now {
        Some(ReleaseExposureReason::FutureObservation)
    } else if now >= expires {
        Some(ReleaseExposureReason::ExpiredObservation)
    } else {
        None
    })
}

#[derive(Clone, Copy)]
struct Declaration {
    unknown: bool,
    required: bool,
    prohibited: bool,
}

impl Declaration {
    fn merge(&mut self, other: Self) {
        self.unknown |= other.unknown;
        self.required |= other.required;
        self.prohibited |= other.prohibited;
    }

    fn expected(self) -> Result<ExpectedExposure, ReleaseExposureReason> {
        match (self.unknown, self.required, self.prohibited) {
            (_, true, true) => Err(ReleaseExposureReason::ConflictingIntent),
            (true, _, _) | (false, false, false) => {
                Err(ReleaseExposureReason::UnknownApplicability)
            }
            (false, true, false) => Ok(ExpectedExposure::Required),
            (false, false, true) => Ok(ExpectedExposure::Prohibited),
        }
    }
}

fn compare_declarations(
    declarations: BTreeMap<ReleaseExposureCoordinate, Declaration>,
    runtime: Result<&RuntimeFactsDto, ReleaseExposureReason>,
) -> ReleaseExposure {
    let mut by_unit = BTreeMap::new();
    let mut findings = Vec::new();
    let mut intent_by_fact = BTreeMap::new();
    for (coordinate, declaration) in &declarations {
        intent_by_fact
            .entry(coordinate.fact_key())
            .and_modify(|intent: &mut Declaration| intent.merge(*declaration))
            .or_insert(*declaration);
    }
    for coordinate in declarations.keys() {
        let result = intent_by_fact[&coordinate.fact_key()]
            .expected()
            .and_then(|intent| compare_observation(coordinate, intent, runtime?));
        let verdict = match result {
            Ok(()) => ReleaseCheck::Match,
            Err(reason) => {
                let verdict = if reason.is_mismatch() {
                    ReleaseCheck::Mismatch
                } else {
                    ReleaseCheck::Unknown
                };
                findings.push(ReleaseExposureFinding {
                    coordinate: Some(coordinate.clone()),
                    reason,
                });
                verdict
            }
        };
        by_unit
            .entry(coordinate.unit.clone())
            .and_modify(|old| *old = combine(*old, verdict))
            .or_insert(verdict);
    }
    if by_unit.is_empty() {
        findings.push(ReleaseExposureFinding {
            coordinate: None,
            reason: ReleaseExposureReason::NoExpectation,
        });
    }
    let status = by_unit
        .values()
        .copied()
        .reduce(combine)
        .unwrap_or(ReleaseCheck::Unknown);
    ReleaseExposure {
        status,
        by_unit,
        findings,
        runtime_matches_context: runtime.is_ok(),
    }
}

fn compare_observation(
    coordinate: &ReleaseExposureCoordinate,
    expected: ExpectedExposure,
    runtime: &RuntimeFactsDto,
) -> Result<(), ReleaseExposureReason> {
    let position = runtime
        .facts
        .binary_search_by(|fact| {
            (
                fact.surface.as_str(),
                fact.dimension.as_str(),
                fact.key.as_str(),
            )
                .cmp(&coordinate.fact_key())
        })
        .map_err(|_| ReleaseExposureReason::MissingFact)?;
    let observed = match runtime.facts[position].value {
        FactValueDto::Boolean(true) => ObservedExposure::True,
        FactValueDto::Boolean(false) => ObservedExposure::False,
        _ => return Err(ReleaseExposureReason::WrongFactType),
    };
    match compare_exposure(expected, observed) {
        ExposureComparison::Match => Ok(()),
        ExposureComparison::Unknown => Err(ReleaseExposureReason::UnknownApplicability),
        ExposureComparison::Mismatch if expected == ExpectedExposure::Required => {
            Err(ReleaseExposureReason::RequiredDisabled)
        }
        ExposureComparison::Mismatch => Err(ReleaseExposureReason::ProhibitedEnabled),
    }
}

fn combine(left: ReleaseCheck, right: ReleaseCheck) -> ReleaseCheck {
    match (left, right) {
        (ReleaseCheck::Unknown, _) | (_, ReleaseCheck::Unknown) => ReleaseCheck::Unknown,
        (ReleaseCheck::Mismatch, _) | (_, ReleaseCheck::Mismatch) => ReleaseCheck::Mismatch,
        _ => ReleaseCheck::Match,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eqm_domain::{EvidenceScopeSubject, EvidenceSubject, SelectorText, Sha256Digest};
    use eqm_protocol::{
        EvidenceSubjectDto, EvidenceSubjectV2Dto, RuntimeFactDto, RuntimeFactsV2Dto,
        ScopeSubjectDto,
    };
    use serde_json::json;

    fn observation(facts: Vec<RuntimeFactDto>) -> RuntimeFactsDto {
        RuntimeFactsDto {
            schema: eqm_protocol::RUNTIME_FACTS_SCHEMA.to_string(),
            provider: "runtime.fixture".into(),
            subject: EvidenceSubjectDto {
                repository: "https://example.invalid/fixture".into(),
                repository_id_digest: Sha256Digest::hash_content(b"fixture repository").to_string(),
                scope: ScopeSubjectDto::Target {
                    target: "web".into(),
                },
                source_commit: "a".repeat(40),
                build_id: Some("fixture".into()),
                artifact_digest: Some(Sha256Digest::hash_content(b"fixture artifact").to_string()),
                target_configuration_digest: Sha256Digest::hash_content(b"fixture configuration")
                    .to_string(),
            },
            target: "web".into(),
            profile_values: Vec::new(),
            observed_at: "2026-08-08T12:00:00Z".into(),
            expires_at: "2026-08-08T13:00:00Z".into(),
            facts,
            producer: "producer://runtime/fixture/run".into(),
            claimed_trust: "signed_ci".into(),
            facts_digest: Sha256Digest::hash_content(b"fixture facts").to_string(),
        }
    }

    #[test]
    fn only_exact_declared_coordinates_count_toward_the_unit_and_gate() -> Result<(), Box<dyn Error>>
    {
        let unit = UnitId::new("account.signup")?;
        let surface = SurfaceId::new("account.create.signup.identifier")?;
        let coordinate = |route: Option<RouteSelector>| ReleaseExposureCoordinate {
            unit: unit.clone(),
            surface: surface.clone(),
            route,
        };
        let required = Declaration {
            unknown: false,
            required: true,
            prohibited: false,
        };
        let prohibited = Declaration {
            unknown: false,
            required: false,
            prohibited: true,
        };
        let expectations = BTreeMap::from([
            (coordinate(None), required),
            (coordinate(Some(RouteSelector::new("/signup")?)), required),
            (
                coordinate(Some(RouteSelector::new("/signup/disabled")?)),
                prohibited,
            ),
        ]);
        let fact = |dimension: &str, key: &str, value| RuntimeFactDto {
            surface: surface.to_string(),
            dimension: dimension.into(),
            key: key.into(),
            value,
        };
        let mut runtime = observation(vec![
            fact("availability", "enabled", FactValueDto::Boolean(true)),
            fact("route", "/signup", FactValueDto::Boolean(true)),
            fact("route", "/signup/disabled", FactValueDto::Boolean(false)),
            fact("route", "/unrelated", FactValueDto::Boolean(true)),
        ]);
        let exact = compare_declarations(expectations.clone(), Ok(&runtime));
        assert_eq!(exact.status(), ReleaseCheck::Match);
        assert_eq!(
            exact.unit_statuses(),
            &BTreeMap::from([(unit.clone(), ReleaseCheck::Match)])
        );
        assert!(exact.findings().is_empty());

        runtime.facts[1].value = FactValueDto::Boolean(false);
        runtime.facts[2].value = FactValueDto::Boolean(true);
        let mismatch = compare_declarations(expectations.clone(), Ok(&runtime));
        assert_eq!(mismatch.status(), ReleaseCheck::Mismatch);
        assert_eq!(
            mismatch
                .findings()
                .iter()
                .map(|finding| finding.reason)
                .collect::<Vec<_>>(),
            [
                ReleaseExposureReason::RequiredDisabled,
                ReleaseExposureReason::ProhibitedEnabled
            ]
        );

        runtime.facts.remove(2);
        let missing = compare_declarations(expectations.clone(), Ok(&runtime));
        assert_eq!(missing.status(), ReleaseCheck::Unknown);
        assert_eq!(
            missing
                .findings()
                .iter()
                .map(|finding| finding.reason)
                .collect::<Vec<_>>(),
            [
                ReleaseExposureReason::RequiredDisabled,
                ReleaseExposureReason::MissingFact
            ]
        );

        runtime.facts[0].value = FactValueDto::Symbol("enabled".to_owned());
        let wrong_type = compare_declarations(expectations.clone(), Ok(&runtime));
        assert_eq!(
            wrong_type.findings()[0].reason,
            ReleaseExposureReason::WrongFactType
        );
        assert_eq!(wrong_type.status(), ReleaseCheck::Unknown);

        let untrusted = compare_declarations(
            expectations,
            Err(ReleaseExposureReason::UnverifiedObservation),
        );
        assert_eq!(untrusted.status(), ReleaseCheck::Unknown);
        assert!(!untrusted.runtime_matches_context());
        assert!(
            untrusted
                .findings()
                .iter()
                .all(|finding| finding.reason == ReleaseExposureReason::UnverifiedObservation)
        );
        Ok(())
    }

    #[test]
    fn conflicting_intent_is_unknown_for_every_unit_owning_the_fact() -> Result<(), Box<dyn Error>>
    {
        let surface = SurfaceId::new("account.create.signup.identifier")?;
        let coordinate = |unit| {
            Ok::<_, Box<dyn Error>>(ReleaseExposureCoordinate {
                unit: UnitId::new(unit)?,
                surface: surface.clone(),
                route: Some(RouteSelector::new("/signup")?),
            })
        };
        let expectations = BTreeMap::from([
            (
                coordinate("account.signup")?,
                Declaration {
                    unknown: false,
                    required: true,
                    prohibited: false,
                },
            ),
            (
                coordinate("account.signin")?,
                Declaration {
                    unknown: false,
                    required: false,
                    prohibited: true,
                },
            ),
        ]);
        let runtime = observation(vec![RuntimeFactDto {
            surface: surface.to_string(),
            dimension: "route".into(),
            key: "/signup".into(),
            value: FactValueDto::Boolean(true),
        }]);
        let compared = compare_declarations(expectations, Ok(&runtime));
        assert_eq!(compared.status(), ReleaseCheck::Unknown);
        assert_eq!(compared.unit_statuses().len(), 2);
        assert!(
            compared
                .unit_statuses()
                .values()
                .all(|value| *value == ReleaseCheck::Unknown)
        );
        assert_eq!(compared.findings().len(), 2);
        assert!(
            compared
                .findings()
                .iter()
                .all(|finding| finding.reason == ReleaseExposureReason::ConflictingIntent)
        );
        Ok(())
    }

    #[test]
    fn exact_runtime_validity_is_closed_at_expiry() -> Result<(), Box<dyn Error>> {
        let observation = observation(Vec::new());
        for (at, reason) in [
            (
                "2026-08-08T11:59:59Z",
                Some(ReleaseExposureReason::FutureObservation),
            ),
            ("2026-08-08T12:00:00Z", None),
            (
                "2026-08-08T13:00:00Z",
                Some(ReleaseExposureReason::ExpiredObservation),
            ),
        ] {
            assert_eq!(runtime_time(&observation, at.parse()?)?, reason, "{at}");
        }
        Ok(())
    }

    #[test]
    fn checked_v2_runtime_uses_the_same_exact_route_comparison() -> Result<(), Box<dyn Error>> {
        let target = TargetId::new("web")?;
        let subject = EvidenceSubject::new(
            "https://example.invalid/fixture".parse()?,
            Sha256Digest::hash_content(b"fixture repo"),
            EvidenceScopeSubject::Target(target),
            "a".repeat(40).parse()?,
            Some(SelectorText::new("fixture build")?),
            Some(Sha256Digest::hash_content(b"fixture artifact")),
            Sha256Digest::hash_content(b"fixture configuration"),
        );
        let coordinate = ReleaseExposureCoordinate {
            unit: UnitId::new("account.signup")?,
            surface: SurfaceId::new("account.create.signup.identifier")?,
            route: Some(RouteSelector::new("/signup")?),
        };
        let mut original = json!({
            "schema": eqm_protocol::RUNTIME_FACTS_SCHEMA_V2.to_string(),
            "provider": "runtime.fixture",
            "subject": EvidenceSubjectV2Dto::try_from(&subject)?,
            "target": "web",
            "profile_values": [],
            "observed_at": "2026-08-08T12:00:00Z",
            "expires_at": "2026-08-08T13:00:00Z",
            "facts": [{
                "surface": coordinate.surface.as_str(), "dimension": "route", "key": "/signup",
                "value": { "type": "boolean", "value": false }
            }],
            "producer": "producer://runtime/fixture/run",
            "claimed_trust": "signed_ci",
        });
        let digest = Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&original)?);
        original["facts_digest"] = json!(digest.to_string());
        let checked = RuntimeFactsV2Dto::from_json(&serde_json::to_vec(&original)?)?;
        let runtime = crate::trust::checked_runtime_v2(checked, &subject, digest)?;
        assert_eq!(
            compare_observation(&coordinate, ExpectedExposure::Required, &runtime),
            Err(ReleaseExposureReason::RequiredDisabled)
        );
        assert_eq!(
            compare_observation(&coordinate, ExpectedExposure::Prohibited, &runtime),
            Ok(())
        );
        Ok(())
    }
}
