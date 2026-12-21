//! Findings from one evaluated development scope and captured structure.

use super::{PreparedDevelopmentDecision, projection};
use crate::evaluation::StoredDevelopmentEvaluation;
use crate::{
    PreparedObligationIdentities, PreparedObligations, PreparedSession,
    PreparedStructuralObservations,
};
use eqm_domain::{Diagnostic, DiagnosticCode, Severity};
use eqm_engine::ScopeSubject;
use eqm_protocol::{CheckResultDto, CommandIdentity, FacetStatusDto, FindingDto, ResultStatusDto};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

/// One check view and its matching diagnostics and complete blocker count.
pub struct DevelopmentFindings {
    /// Protocol check result with full scope counts and selected findings.
    pub result: CheckResultDto,
    /// Diagnostics that accompany the view.
    pub diagnostics: Vec<Diagnostic>,
    /// Blocking count for the complete evaluated scope.
    pub blocking: u64,
}

impl PreparedDevelopmentDecision<'_> {
    /// Projects findings without opening evidence or changing the evaluation.
    pub fn findings(&self) -> Result<DevelopmentFindings, Box<dyn Error>> {
        self.project_findings(&BTreeSet::new(), &BTreeSet::new())
    }

    /// Filters a captured findings view without narrowing its decision scope.
    pub fn findings_for(
        &self,
        units: &BTreeSet<String>,
        targets: &BTreeSet<String>,
    ) -> Result<DevelopmentFindings, Box<dyn Error>> {
        projection::validate_scope_filters(
            self.workspace.finalized().graph(),
            units.iter().map(String::as_str),
            targets.iter().map(String::as_str),
        )?;
        if !has_policy_coordinates(self.scope.derivation(), units, targets) {
            return Err(projection::DevelopmentQueryInputError::NoPolicyCoordinates.into());
        }
        self.project_findings(units, targets)
    }

    fn project_findings(
        &self,
        units: &BTreeSet<String>,
        targets: &BTreeSet<String>,
    ) -> Result<DevelopmentFindings, Box<dyn Error>> {
        project_development_findings(
            self.workspace,
            &self.scope,
            &self.identities,
            &self.evaluated,
            &self.structure,
            units,
            targets,
        )
    }
}

/// Tests the requested check view against the prepared policy coordinates.
#[must_use]
pub fn has_policy_coordinates(
    scope: &eqm_engine::ObligationDerivation,
    units: &BTreeSet<String>,
    targets: &BTreeSet<String>,
) -> bool {
    let visible = |unit: &str, subject: Option<&ScopeSubject>| {
        visible_coordinate(unit, subject, units, targets)
    };
    scope
        .obligations
        .keys()
        .any(|key| visible(key.unit.as_str(), Some(&key.subject)))
        || scope
            .unresolved
            .iter()
            .any(|key| visible(key.unit.as_str(), key.subject.as_ref()))
}

/// Projects an evaluated development scope and its structural observations.
/// Unit and target filters limit displayed findings while counts retain the full scope.
pub fn project_development_findings(
    workspace: &PreparedSession,
    prepared: &PreparedObligations<'_>,
    identities: &PreparedObligationIdentities,
    evaluation: &StoredDevelopmentEvaluation,
    structure: &PreparedStructuralObservations,
    units: &BTreeSet<String>,
    targets: &BTreeSet<String>,
) -> Result<DevelopmentFindings, Box<dyn Error>> {
    let graph = workspace.finalized().graph();
    let scope = prepared.derivation();
    let visible = |unit: &str, subject: Option<&ScopeSubject>| {
        visible_coordinate(unit, subject, units, targets)
    };
    let mut findings = BTreeSet::new();
    let mut diagnostics = Vec::new();
    let mut counts = BTreeMap::new();

    for binding in graph.bindings().values() {
        let report = structure
            .reports()
            .get(binding.id())
            .ok_or("binding structure")?;
        let visible = (units.is_empty() || units.contains(binding.unit().as_str()))
            && (targets.is_empty() || targets.contains(binding.target().as_str()));
        for finding in &report.findings {
            let projected = projection::structural_finding(binding, finding);
            let structural_status = projected.status;
            *counts.entry(structural_status).or_insert(0) += 1;
            if !visible {
                continue;
            }
            let coordinate = projected
                .obligation
                .as_deref()
                .ok_or("structural finding coordinate")?;
            diagnostics.push(Diagnostic::new(
                DiagnosticCode::from_number(200).ok_or("diagnostic code")?,
                Severity::Error,
                format!("{coordinate} is {structural_status:?}: {:?}", finding.kind),
                None,
                Vec::new(),
                Some(
                    "Correct artifact structure and provide independent role observations.".into(),
                ),
            )?);
            findings.insert(projected);
        }
    }

    for (coordinate, decision) in evaluation.conformance().resolution().decisions() {
        let status = projection::facet_status(decision.status());
        *counts.entry(status).or_insert(0) += 1;
        if !projection::is_blocking_facet_status(status) {
            continue;
        }
        if !visible(coordinate.unit.as_str(), Some(&coordinate.subject)) {
            continue;
        }
        let id = identities
            .identities()
            .get(coordinate)
            .ok_or("prepared obligation identity")?
            .reference();
        let evidence = evaluation
            .evidence(coordinate)
            .and_then(|references| references.first())
            .map(ToString::to_string);
        diagnostics.push(projection::evidence_diagnostic(
            &id,
            decision,
            evidence.is_some(),
        )?);
        findings.insert(FindingDto {
            diagnostic_code: "EQM-E0500".to_owned(),
            obligation: Some(id),
            status,
            evidence,
            waiver: None,
        });
    }
    for coordinate in &scope.unresolved {
        if coordinate.reason == eqm_engine::UnresolvedReason::NotApplicable {
            *counts.entry(FacetStatusDto::NotApplicable).or_insert(0) += 1;
            continue;
        }
        if coordinate.reason == eqm_engine::UnresolvedReason::UnmatchedPolicy {
            continue;
        }
        *counts.entry(FacetStatusDto::Unknown).or_insert(0) += 1;
        if (units.is_empty() || units.contains(coordinate.unit.as_str()))
            && (targets.is_empty()
                || coordinate.subject.as_ref().is_none_or(|subject| {
                    subject_matches(subject, targets)
                        || coordinate.reason == eqm_engine::UnresolvedReason::UnknownParticipation
                }))
        {
            findings.insert(FindingDto {
                diagnostic_code: "EQM-E0501".to_owned(),
                obligation: Some(projection::unresolved_label(coordinate)),
                status: FacetStatusDto::Unknown,
                evidence: None,
                waiver: None,
            });
        }
    }
    diagnostics.extend(projection::scope_diagnostics(scope)?);
    let blocking: u64 = counts
        .iter()
        .filter_map(|(&status, &count)| {
            projection::is_blocking_facet_status(status).then_some(count)
        })
        .sum();
    let status = if blocking > 0 {
        ResultStatusDto::Error
    } else if counts.is_empty() {
        ResultStatusDto::Partial
    } else {
        ResultStatusDto::Ok
    };
    let result = CheckResultDto {
        kind: CommandIdentity::Check,
        status,
        obligation_counts: counts,
        findings,
    };
    Ok(DevelopmentFindings {
        result,
        diagnostics,
        blocking,
    })
}

fn visible_coordinate(
    unit: &str,
    subject: Option<&ScopeSubject>,
    units: &BTreeSet<String>,
    targets: &BTreeSet<String>,
) -> bool {
    (units.is_empty() || units.contains(unit))
        && (targets.is_empty() || subject.is_none_or(|subject| subject_matches(subject, targets)))
}

fn subject_matches(subject: &ScopeSubject, targets: &BTreeSet<String>) -> bool {
    subject
        .targets()
        .iter()
        .any(|target| targets.contains(target.as_str()))
}
