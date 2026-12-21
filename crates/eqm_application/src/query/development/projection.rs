//! Common development status and evidence projections for read-only views.

use eqm_engine::{Obligation, ObligationDerivation, ScopeSubject};
use eqm_protocol::{FacetStatusDto, ObligationDto, ProfileValueDto};
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// A requested presentation filter cannot select a development view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DevelopmentQueryInputError {
    /// The unit is absent from the selected workspace.
    UnknownUnit(String),
    /// The target is absent from the selected workspace.
    UnknownTarget(String),
    /// The requested unit has no evaluated policy coordinates.
    OutsideScope,
    /// The check filters show no policy coordinates.
    NoPolicyCoordinates,
}

impl Display for DevelopmentQueryInputError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownUnit(unit) => write!(formatter, "selected an unknown unit `{unit}`"),
            Self::UnknownTarget(target) => {
                write!(formatter, "selected an unknown target `{target}`")
            }
            Self::OutsideScope => {
                formatter.write_str("context unit did not resolve to selected scope")
            }
            Self::NoPolicyCoordinates => {
                formatter.write_str("check selected no policy coordinates")
            }
        }
    }
}

impl Error for DevelopmentQueryInputError {}

/// Resolves inspection filters against the already prepared graph.
pub fn validate_scope_filters<'a>(
    graph: &eqm_domain::WorkspaceGraph,
    units: impl IntoIterator<Item = &'a str>,
    targets: impl IntoIterator<Item = &'a str>,
) -> Result<(), DevelopmentQueryInputError> {
    for unit in units {
        let known = graph.capabilities().keys().any(|id| id.as_str() == unit)
            || graph.journeys().keys().any(|id| id.as_str() == unit)
            || graph.surfaces().keys().any(|id| id.as_str() == unit)
            || graph.fragments().keys().any(|(id, _)| id.as_str() == unit);
        if !known {
            return Err(DevelopmentQueryInputError::UnknownUnit(unit.into()));
        }
    }
    for target in targets {
        if !target
            .parse::<eqm_domain::TargetId>()
            .is_ok_and(|id| graph.targets().contains_key(&id))
        {
            return Err(DevelopmentQueryInputError::UnknownTarget(target.into()));
        }
    }
    Ok(())
}

/// Diagnostic for a blocking captured evidence decision.
pub fn evidence_diagnostic(
    reference: &str,
    decision: &eqm_engine::FacetDecision,
    has_evidence: bool,
) -> Result<eqm_domain::Diagnostic, Box<dyn Error>> {
    let status = decision.status();
    let message = if status == eqm_engine::FacetStatus::Missing && !has_evidence {
        format!("required evidence is missing for `{reference}`")
    } else {
        format!(
            "required evidence for `{reference}` is {status:?}: {:?}",
            decision.reasons()
        )
    };
    Ok(eqm_domain::Diagnostic::new(
        eqm_domain::DiagnosticCode::from_number(500).ok_or("diagnostic code")?,
        eqm_domain::Severity::Error,
        message,
        None,
        Vec::new(),
        Some("Provide current trusted evidence for this exact obligation.".into()),
    )?)
}

fn obligation_with_reference(
    obligation: &Obligation,
    reference: String,
) -> Result<ObligationDto, Box<dyn Error>> {
    let scope = match &obligation.key.subject {
        ScopeSubject::Target(_) => "each_target",
        ScopeSubject::Provider(_) | ScopeSubject::CheckedProvider(_) => "shared_provider",
        ScopeSubject::TargetSet(_) | ScopeSubject::Scenario(_) => "end_to_end",
    };
    let subject = scope_label(&obligation.key.subject);
    let mut profile_values = Vec::new();
    for selected in obligation.key.profiles.values() {
        for (dimension, value) in selected.values() {
            let value = value.as_ref().ok_or("unknown selected profile value")?;
            profile_values.push(ProfileValueDto::from_parts(
                selected.id(),
                selected.revision(),
                dimension,
                value,
            ));
        }
    }
    Ok(ObligationDto {
        id: reference,
        policy: format!(
            "{}@{}",
            obligation.key.policy, obligation.key.policy_revision
        ),
        profile_values,
        unit: obligation.key.unit.to_string(),
        requirement: obligation.key.requirement.to_string(),
        scope: scope.to_owned(),
        scope_subject: subject,
        facet: obligation.key.facet.to_string(),
        minimum_trust: obligation.strength.minimum_trust.to_string(),
        maximum_age_ms: obligation.strength.maximum_age.get(),
        minimum_count: obligation.strength.minimum_count.get(),
        status: FacetStatusDto::Missing,
        evidence: BTreeSet::new(),
        waiver: None,
    })
}

/// Projects one checked obligation and its captured decision.
pub fn evaluated_obligation_dto(
    obligation: &Obligation,
    evaluated: &super::DevelopmentExplanation<'_>,
) -> Result<ObligationDto, Box<dyn Error>> {
    if &obligation.key != evaluated.coordinate {
        return Err("obligation and decision coordinates differ".into());
    }
    let mut dto = obligation_with_reference(obligation, evaluated.reference.clone())?;
    dto.status = facet_status(evaluated.decision.status());
    dto.evidence = evaluated
        .observations
        .into_iter()
        .flatten()
        .filter(|(_, disposition)| {
            **disposition == crate::evaluation::StoredEvidenceDisposition::Admitted
        })
        .map(|(receipt, _)| receipt.digest.to_string())
        .collect();
    dto.waiver = super::contributing_waiver(evaluated.decision).map(ToString::to_string);
    Ok(dto)
}

/// Projects the evaluator's facet status without changing its meaning.
pub const fn facet_status(status: eqm_engine::FacetStatus) -> FacetStatusDto {
    match status {
        eqm_engine::FacetStatus::Satisfied => FacetStatusDto::Satisfied,
        eqm_engine::FacetStatus::Failed => FacetStatusDto::Failed,
        eqm_engine::FacetStatus::Missing => FacetStatusDto::Missing,
        eqm_engine::FacetStatus::Stale => FacetStatusDto::Stale,
        eqm_engine::FacetStatus::Unknown => FacetStatusDto::Unknown,
        eqm_engine::FacetStatus::Unstable => FacetStatusDto::Unstable,
        eqm_engine::FacetStatus::Waived => FacetStatusDto::Waived,
        eqm_engine::FacetStatus::NotApplicable => FacetStatusDto::NotApplicable,
    }
}

/// Identifies report statuses that block development conformance.
pub const fn is_blocking_facet_status(status: FacetStatusDto) -> bool {
    !matches!(
        status,
        FacetStatusDto::Satisfied | FacetStatusDto::Waived | FacetStatusDto::NotApplicable
    )
}

/// Projects one recorded binding finding without reading the target.
pub(super) fn structural_finding(
    binding: &eqm_domain::Binding,
    finding: &eqm_engine::StructureFinding,
) -> eqm_protocol::FindingDto {
    let status = if finding.kind == eqm_engine::StructureFindingKind::RoleUnknown {
        FacetStatusDto::Unknown
    } else {
        FacetStatusDto::Failed
    };
    eqm_protocol::FindingDto {
        diagnostic_code: "EQM-E0200".to_owned(),
        obligation: Some(format!("structure:{}:{}", binding.id(), finding.artifact)),
        status,
        evidence: None,
        waiver: None,
    }
}

/// Descriptive unresolved coordinate reference; it is not an obligation digest.
pub(super) fn unresolved_label(coordinate: &eqm_engine::UnresolvedCoordinate) -> String {
    let subject = match &coordinate.subject {
        None => "absent-scope-authority".to_owned(),
        Some(ScopeSubject::Target(id)) => format!("target:{id}"),
        Some(ScopeSubject::Provider(id)) => format!("provider:{id}"),
        Some(ScopeSubject::TargetSet(_)) => "reference-target-set".to_owned(),
        Some(ScopeSubject::CheckedProvider(scope)) => format!("provider:{}", scope.provider()),
        Some(ScopeSubject::Scenario(scope)) => format!(
            "scenario:{}@{}",
            scope.scenario().id(),
            scope.scenario().revision()
        ),
    };
    format!(
        "unresolved:{}:{}:{subject}",
        coordinate.unit, coordinate.requirement
    )
}

/// Keeps every non-authorizing unresolved coordinate visible to report adapters.
/// No evidence, runner, clock or authority effect is performed here.
pub fn scope_diagnostics(
    derived: &ObligationDerivation,
) -> Result<Vec<eqm_domain::Diagnostic>, Box<dyn Error>> {
    derived
        .unresolved
        .iter()
        .filter(|coordinate| {
            matches!(
                coordinate.reason,
                eqm_engine::UnresolvedReason::UnknownApplicability
                    | eqm_engine::UnresolvedReason::UnknownParticipation
                    | eqm_engine::UnresolvedReason::MissingScopeAuthority
            )
        })
        .map(|coordinate| {
            Ok(eqm_domain::Diagnostic::new(
                eqm_domain::DiagnosticCode::from_number(501).ok_or("diagnostic code")?,
                eqm_domain::Severity::Error,
                format!(
                    "required scope `{}` is unresolved: {:?}",
                    unresolved_label(coordinate),
                    coordinate.reason
                ),
                None,
                Vec::new(),
                Some("Supply complete exact scope, participation and profile authority.".into()),
            )?)
        })
        .collect()
}

/// Descriptive exact scope details; this label is not an authorizing digest.
fn scope_label(subject: &ScopeSubject) -> String {
    match subject {
        ScopeSubject::Target(value) => format!("target:{value}"),
        ScopeSubject::Provider(value) => format!("provider:{value}"),
        ScopeSubject::TargetSet(values) => format!(
            "targets:{}",
            values
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",")
        ),
        ScopeSubject::CheckedProvider(scope) => format!(
            "provider:{};dependers:[{}];assignments:[{}];dependencies:[{}]",
            scope.provider(),
            scope
                .dependers()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
            scope
                .assignments()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
            scope
                .dependencies()
                .iter()
                .map(|(from, to)| format!("{from}>{to}"))
                .collect::<Vec<_>>()
                .join(",")
        ),
        ScopeSubject::Scenario(scope) => format!(
            "scenario:{}@{};participants:[{}];dependencies:[{}]",
            scope.scenario().id(),
            scope.scenario().revision(),
            scope
                .participants()
                .iter()
                .map(|participant| {
                    let actor = match participant.subject() {
                        eqm_domain::ScenarioSubject::Target(id) => format!("target:{id}"),
                        eqm_domain::ScenarioSubject::Provider(id) => format!("provider:{id}"),
                    };
                    format!(
                        "{}/{}/{actor}",
                        participant.occurrence(),
                        participant.role()
                    )
                })
                .collect::<Vec<_>>()
                .join(","),
            scope
                .dependencies()
                .iter()
                .map(|edge| format!("{}>{}", edge.from(), edge.to()))
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}
