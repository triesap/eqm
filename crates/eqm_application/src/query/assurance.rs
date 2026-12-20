//! Matrix projections over independently checked comparison conclusions.

use crate::CheckedComparisonConclusion;
use eqm_domain::{TargetId, UnitId};
use eqm_engine::{
    CompletePolicyResolution, EquivalenceStatus, Matrix, MatrixAxisKey, MatrixError, MatrixKind,
    MatrixStatus, MatrixValue, generate_evaluated_matrix, generate_matrix,
};
use std::collections::{BTreeMap, BTreeSet};

/// Projects checked cohort conclusions onto their declared relational units.
/// A development resolution supplies visible scope and references. Ordinary
/// participant conformance alone cannot establish comparison.
pub fn generate_comparison_matrix(
    resolution: &CompletePolicyResolution,
    comparison: Option<&CheckedComparisonConclusion<'_>>,
    unit: Option<&UnitId>,
    target: Option<&TargetId>,
) -> Result<Matrix, MatrixError> {
    if comparison.is_some_and(|comparison| {
        comparison.universe() != resolution.universe()
            || (!comparison.assessments().is_empty()
                && !comparison
                    .assessments()
                    .values()
                    .any(|assessment| assessment.resolution() == resolution))
    }) {
        return Err(MatrixError::ForeignAssessmentContext);
    }
    let relational_units: BTreeSet<_> = comparison
        .into_iter()
        .flat_map(|checked| checked.relations().keys())
        .map(|key| &key.unit)
        .collect();
    let conformance = generate_evaluated_matrix(MatrixKind::Conformance, resolution, unit, None)?;
    let column = target.cloned().map(MatrixAxisKey::Target);
    let mut rows = BTreeMap::new();
    let mut values = BTreeMap::new();
    for (row, cells) in conformance
        .rows
        .into_iter()
        .zip(conformance.cells.chunks(conformance.columns.len()))
    {
        if column.as_ref().is_some_and(|column| {
            !cells.iter().any(|cell| {
                &cell.column == column
                    && (cell.value.status != MatrixStatus::Unknown
                        || !cell.value.obligations.is_empty()
                        || !cell.value.diagnostics.is_empty())
            })
        }) {
            continue;
        }
        let mut value = MatrixValue::default();
        for cell in cells {
            value
                .obligations
                .extend(cell.value.obligations.iter().cloned());
            value
                .diagnostics
                .extend(cell.value.diagnostics.iter().cloned());
        }
        if let Some(comparison) = comparison.filter(
            |_| matches!(&row.key, MatrixAxisKey::Unit(unit) if relational_units.contains(unit)),
        ) {
            value.status = match comparison.result().status {
                EquivalenceStatus::Equivalent => MatrixStatus::Pass,
                EquivalenceStatus::ConditionallyEquivalent => MatrixStatus::Conditional,
                EquivalenceStatus::NotEquivalent => MatrixStatus::Fail,
                EquivalenceStatus::NoMeaningfulComparison | EquivalenceStatus::Unknown => {
                    MatrixStatus::Unknown
                }
            };
        }
        values.insert((row.key.clone(), MatrixAxisKey::RequiredCohort), value);
        rows.insert(row.key, row.label);
    }
    let label = comparison.map_or_else(
        || "Required target cohort".into(),
        |checked| {
            let (cohort, revision) = checked.cohort();
            format!("{cohort}@{revision} ({})", checked.context_digest()).into_boxed_str()
        },
    );
    generate_matrix(
        MatrixKind::Equivalence,
        rows,
        BTreeMap::from([(MatrixAxisKey::RequiredCohort, label)]),
        values,
    )
}
