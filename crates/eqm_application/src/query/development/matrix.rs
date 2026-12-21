//! Shared matrix read projections over prepared decisions.

use super::{PreparedDevelopmentDecision, projection};
use crate::PreparedObligationIdentities;
use crate::evaluation::StoredDevelopmentEvaluation;
use crate::query::generate_comparison_matrix;
use eqm_domain::{Diagnostic, TargetId, UnitId};
use eqm_engine::{
    Matrix, MatrixAxisKey, MatrixKind, MatrixStatus, RequiredUniverse, generate_evaluated_matrix,
    prepare_release_matrix,
};
use eqm_protocol::{
    CommandIdentity, FacetStatusDto, MatrixAxisDto, MatrixCellDto, MatrixResultDto,
};
use std::collections::BTreeSet;
use std::error::Error;

/// The exact typed matrix result and its diagnostics.
pub struct DevelopmentMatrixView {
    /// Rows, columns and cells from the resolved matrix.
    pub result: MatrixResultDto,
    /// Diagnostics belonging to this projected view.
    pub diagnostics: Vec<Diagnostic>,
}

impl PreparedDevelopmentDecision<'_> {
    /// Uses the captured evaluation and prepared identities for a matrix read.
    pub fn matrix_view(
        &self,
        kind: MatrixKind,
        unit: Option<&str>,
        target: Option<&str>,
    ) -> Result<DevelopmentMatrixView, Box<dyn Error>> {
        projection::validate_scope_filters(self.workspace.finalized().graph(), unit, target)?;
        let unit = unit.map(str::parse).transpose()?;
        let target = target.map(str::parse).transpose()?;
        let evaluation = uses_development_evidence(kind).then_some(&self.evaluated);
        let matrix = prepare_development_matrix(
            kind,
            self.scope.universe(),
            evaluation,
            unit.as_ref(),
            target.as_ref(),
        )?;
        project_development_matrix(
            matrix,
            kind,
            &self.identities,
            evaluation,
            projection::scope_diagnostics(self.scope.derivation())?,
            |_| None,
        )
    }
}

/// Whether the matrix uses the captured development evidence decision.
#[must_use]
pub const fn uses_development_evidence(kind: MatrixKind) -> bool {
    matches!(
        kind,
        MatrixKind::Conformance | MatrixKind::Evidence | MatrixKind::Equivalence
    )
}

/// Builds a matrix without acquiring evidence or assessing a release.
pub fn prepare_development_matrix(
    kind: MatrixKind,
    universe: &RequiredUniverse,
    stored: Option<&StoredDevelopmentEvaluation>,
    unit: Option<&UnitId>,
    target: Option<&TargetId>,
) -> Result<Matrix, Box<dyn Error>> {
    if uses_development_evidence(kind) {
        let resolution = stored
            .ok_or("matrix evaluation unavailable")?
            .conformance()
            .resolution();
        return if kind == MatrixKind::Equivalence {
            Ok(generate_comparison_matrix(resolution, None, unit, target)?)
        } else {
            Ok(generate_evaluated_matrix(kind, resolution, unit, target)?)
        };
    }
    Ok(prepare_release_matrix(kind, universe, unit, target)?)
}

/// Projects a prepared matrix without changing its decisions or scope.
pub fn project_development_matrix(
    mut matrix: Matrix,
    kind: MatrixKind,
    identities: &PreparedObligationIdentities,
    stored: Option<&StoredDevelopmentEvaluation>,
    mut diagnostics: Vec<Diagnostic>,
    release_unavailability: impl Fn(&MatrixAxisKey) -> Option<&'static str>,
) -> Result<DevelopmentMatrixView, Box<dyn Error>> {
    if matches!(
        kind,
        MatrixKind::Exposure | MatrixKind::Release | MatrixKind::Equivalence
    ) {
        let code = eqm_domain::DiagnosticCode::from_number(502).ok_or("diagnostic code")?;
        let mut reasons = BTreeSet::new();
        for cell in &mut matrix.cells {
            if cell.value.status != MatrixStatus::Unknown || cell.value.diagnostics.contains(&code)
            {
                continue;
            }
            let reason = if kind == MatrixKind::Equivalence {
                "An independently checked comparison for the complete target cohort is unavailable."
            } else {
                release_unavailability(&cell.column)
                    .unwrap_or("An exact release record was not selected for this target.")
            };
            cell.value.diagnostics.insert(code);
            reasons.insert(reason);
        }
        for reason in reasons {
            diagnostics.push(eqm_domain::Diagnostic::new(
                code,
                eqm_domain::Severity::Warning,
                reason,
                None,
                Vec::new(),
                Some("Supply the exact subject and current independent assessment inputs.".into()),
            )?);
        }
    }
    if let Some(stored) = stored {
        let coordinates: BTreeSet<_> = matrix
            .cells
            .iter()
            .flat_map(|cell| cell.value.obligations.iter())
            .collect();
        for coordinate in coordinates {
            let Some(decision) = stored
                .conformance()
                .resolution()
                .decisions()
                .get(coordinate)
            else {
                continue;
            };
            if !projection::is_blocking_facet_status(projection::facet_status(decision.status())) {
                continue;
            }
            let identity = identities
                .identities()
                .get(coordinate)
                .ok_or("matrix obligation identity")?;
            diagnostics.push(projection::evidence_diagnostic(
                &identity.reference(),
                decision,
                stored.evidence(coordinate).is_some(),
            )?);
        }
    }
    let result = MatrixResultDto {
        kind: CommandIdentity::Matrix,
        matrix_kind: kind_name(kind).to_owned(),
        rows: matrix
            .rows
            .iter()
            .map(|axis| MatrixAxisDto {
                id: axis_id(&axis.key),
                label: axis.label.to_string(),
            })
            .collect(),
        columns: matrix
            .columns
            .iter()
            .map(|axis| MatrixAxisDto {
                id: axis_id(&axis.key),
                label: axis.label.to_string(),
            })
            .collect(),
        cells: matrix
            .cells
            .iter()
            .map(|cell| {
                Ok(MatrixCellDto {
                    row: axis_id(&cell.row),
                    column: axis_id(&cell.column),
                    status: status(cell.value.status),
                    obligations: cell
                        .value
                        .obligations
                        .iter()
                        .map(|key| {
                            identities
                                .identities()
                                .get(key)
                                .map(|identity| identity.reference())
                                .ok_or("matrix obligation identity")
                        })
                        .collect::<Result<_, _>>()?,
                    diagnostic_codes: cell
                        .value
                        .diagnostics
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                })
            })
            .collect::<Result<BTreeSet<_>, Box<dyn Error>>>()?,
    };
    Ok(DevelopmentMatrixView {
        result,
        diagnostics,
    })
}

fn kind_name(kind: MatrixKind) -> &'static str {
    match kind {
        MatrixKind::Conformance => "conformance",
        MatrixKind::Evidence => "evidence",
        MatrixKind::Exposure => "exposure",
        MatrixKind::Release => "release",
        MatrixKind::Equivalence => "equivalence",
    }
}

/// Parses the exact public development matrix kind.
pub fn parse_matrix_kind(value: &str) -> Result<MatrixKind, Box<dyn Error>> {
    Ok(match value {
        "conformance" => MatrixKind::Conformance,
        "evidence" => MatrixKind::Evidence,
        "exposure" => MatrixKind::Exposure,
        "release" => MatrixKind::Release,
        "equivalence" => MatrixKind::Equivalence,
        _ => return Err("matrix kind".into()),
    })
}

fn axis_id(value: &MatrixAxisKey) -> String {
    match value {
        MatrixAxisKey::Unit(value) => format!("unit:{value}"),
        MatrixAxisKey::Target(value) => format!("target:{value}"),
        MatrixAxisKey::Facet(value) => format!("facet:{value}"),
        MatrixAxisKey::RequiredCohort => "cohort:required-targets".to_owned(),
        MatrixAxisKey::ReleaseGate => "gate:release".to_owned(),
    }
}

const fn status(value: MatrixStatus) -> FacetStatusDto {
    match value {
        MatrixStatus::NotApplicable => FacetStatusDto::NotApplicable,
        MatrixStatus::Pass => FacetStatusDto::Satisfied,
        MatrixStatus::Conditional => FacetStatusDto::Waived,
        MatrixStatus::Fail => FacetStatusDto::Failed,
        MatrixStatus::Stale => FacetStatusDto::Stale,
        MatrixStatus::Missing => FacetStatusDto::Missing,
        MatrixStatus::Unstable => FacetStatusDto::Unstable,
        MatrixStatus::Unknown => FacetStatusDto::Unknown,
    }
}
