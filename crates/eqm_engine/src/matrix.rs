//! Stable exhaustive matrix construction for evaluation views.

use crate::{
    CompletePolicyResolution, FacetStatus, ObligationKey, RequiredUniverse, ScopeSubject,
    UnresolvedCoordinate, UnresolvedReason,
};
use eqm_domain::{DiagnosticCode, Facet, LocalRequirementId, SurfaceId, TargetId, UnitId};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Closed matrix view family.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum MatrixKind {
    /// Intended and observed exposure facts.
    Exposure,
    /// Obligation and target conformance.
    Conformance,
    /// Evidence coverage, outcome, freshness, and trust.
    Evidence,
    /// Exact release-gate state.
    Release,
    /// Required-target-set equivalence.
    Equivalence,
}

/// Typed stable matrix-axis coordinate.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum MatrixAxisKey {
    /// Required implementation target.
    Target(TargetId),
    /// Contract or fragment-derived unit.
    Unit(UnitId),
    /// Independently evaluated facet.
    Facet(Facet),
    /// The complete required target cohort of the selected policy.
    RequiredCohort,
    /// The exact release gate, which is assessed per release subject.
    ReleaseGate,
}

/// One matrix row or column descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MatrixAxis {
    /// Stable typed coordinate.
    pub key: MatrixAxisKey,
    /// Human-readable bounded label prepared by the caller.
    pub label: Box<str>,
}

/// Closed status vocabulary shared by all matrix views.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum MatrixStatus {
    /// The coordinate does not participate.
    NotApplicable,
    /// Every applicable condition passed.
    Pass,
    /// Only visible waived conditions prevent an unconditional pass.
    Conditional,
    /// A terminal condition failed.
    Fail,
    /// Required evidence is stale.
    Stale,
    /// Required input is missing.
    Missing,
    /// Passing and failing immutable history coexist.
    Unstable,
    /// The result cannot be established from trusted complete input.
    Unknown,
}

/// Prepared value for one populated matrix coordinate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MatrixValue {
    /// Coordinate status.
    pub status: MatrixStatus,
    /// Contributing obligations.
    pub obligations: BTreeSet<ObligationKey>,
    /// Contributing stable diagnostics.
    pub diagnostics: BTreeSet<DiagnosticCode>,
}

impl Default for MatrixValue {
    fn default() -> Self {
        Self {
            status: MatrixStatus::Unknown,
            obligations: BTreeSet::new(),
            diagnostics: BTreeSet::new(),
        }
    }
}

/// One complete matrix cell.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MatrixCell {
    /// Row coordinate.
    pub row: MatrixAxisKey,
    /// Column coordinate.
    pub column: MatrixAxisKey,
    /// Complete value, explicitly unknown when no trusted value was prepared.
    pub value: MatrixValue,
}

/// Complete stable matrix data.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Matrix {
    /// View family.
    pub kind: MatrixKind,
    /// Rows in stable typed-key order.
    pub rows: Vec<MatrixAxis>,
    /// Columns in stable typed-key order.
    pub columns: Vec<MatrixAxis>,
    /// Complete row-major Cartesian cell set.
    pub cells: Vec<MatrixCell>,
}

/// Projects one complete resolution into a conformance or evidence matrix.
/// In an evidence matrix a target filter selects the visible units. Every
/// displayed facet keeps all of its contributing obligations and status.
pub fn generate_evaluated_matrix(
    kind: MatrixKind,
    resolution: &CompletePolicyResolution,
    unit: Option<&UnitId>,
    target: Option<&TargetId>,
) -> Result<Matrix, MatrixError> {
    let evidence = match kind {
        MatrixKind::Evidence => true,
        MatrixKind::Conformance => false,
        _ => return Err(MatrixError::UnsupportedResolutionKind),
    };
    let universe = resolution.universe();
    let visible_target = |key: &ObligationKey| {
        !evidence || target.is_none_or(|selected| key.subject.participates(selected))
    };
    let rows: BTreeMap<_, _> = universe
        .coordinates()
        .iter()
        .filter(|key| visible_target(key))
        .map(|key| &key.unit)
        .chain(
            universe
                .unresolved()
                .iter()
                .filter(|coordinate| coordinate.reason != UnresolvedReason::UnmatchedPolicy)
                .filter(|coordinate| {
                    !evidence
                        || target.is_none_or(|selected| unresolved_affects(coordinate, selected))
                })
                .map(|coordinate| &coordinate.unit),
        )
        .filter(|value| unit.is_none_or(|selected| *value == selected))
        .map(|value| {
            (
                MatrixAxisKey::Unit(value.clone()),
                value.to_string().into_boxed_str(),
            )
        })
        .collect();
    let mut work = crate::MAX_COMPLETE_COVERAGE_WORK;
    let unresolved_facets = if evidence {
        universe
            .unresolved()
            .iter()
            .filter(|coordinate| {
                coordinate.reason != UnresolvedReason::UnmatchedPolicy
                    && rows.contains_key(&MatrixAxisKey::Unit(coordinate.unit.clone()))
            })
            .map(|coordinate| {
                work = work
                    .checked_sub(universe.policy().rules().len())
                    .ok_or(MatrixError::Limit)?;
                let surface_id = SurfaceId::new(coordinate.unit.as_str())
                    .map_err(|_| MatrixError::UnresolvedRequirement)?;
                let requirement_id = LocalRequirementId::new(coordinate.requirement.local())
                    .map_err(|_| MatrixError::UnresolvedRequirement)?;
                let graph = &universe.context.graph;
                let surface = graph
                    .surfaces()
                    .get(&surface_id)
                    .ok_or(MatrixError::UnresolvedRequirement)?;
                let requirement = surface
                    .requirements()
                    .get(&requirement_id)
                    .ok_or(MatrixError::UnresolvedRequirement)?;
                let journey = graph
                    .journeys()
                    .get(surface.journey())
                    .ok_or(MatrixError::UnresolvedRequirement)?;
                let risk = requirement
                    .risk_class()
                    .unwrap_or_else(|| journey.risk_class());
                let mut facets: BTreeSet<_> = crate::obligations::matching_policy_rules(
                    universe.policy(),
                    &coordinate.unit,
                    &coordinate.requirement,
                    risk,
                    requirement,
                )
                .flat_map(|rule| rule.facets().iter().copied())
                .collect();
                if facets.is_empty() {
                    facets.extend(requirement.facets());
                }
                Ok((coordinate, facets))
            })
            .collect::<Result<Vec<_>, MatrixError>>()?
    } else {
        Vec::new()
    };
    let columns: BTreeMap<_, _> = if evidence {
        universe
            .coordinates()
            .iter()
            .filter(|key| rows.contains_key(&MatrixAxisKey::Unit(key.unit.clone())))
            .map(|key| key.facet)
            .chain(
                unresolved_facets
                    .iter()
                    .flat_map(|(_, facets)| facets.iter().copied()),
            )
            .map(|facet| {
                (
                    MatrixAxisKey::Facet(facet),
                    facet.to_string().into_boxed_str(),
                )
            })
            .collect()
    } else {
        universe
            .policy()
            .required_targets()
            .iter()
            .filter(|value| target.is_none_or(|selected| *value == selected))
            .map(|value| {
                (
                    MatrixAxisKey::Target(value.clone()),
                    value.to_string().into_boxed_str(),
                )
            })
            .collect()
    };
    work = work
        .checked_sub(rows.len().saturating_mul(columns.len()))
        .ok_or(MatrixError::Limit)?;
    let mut values = BTreeMap::new();
    for key in universe.coordinates() {
        let row = MatrixAxisKey::Unit(key.unit.clone());
        if !rows.contains_key(&row) {
            continue;
        }
        let decision = resolution.decisions().get(key);
        let status = decision.map_or(MatrixStatus::Unknown, |decision| {
            MatrixStatus::from(decision.status())
        });
        let diagnostic = decision.and(DiagnosticCode::from_number(500));
        if evidence {
            include_value(
                &mut values,
                (row, MatrixAxisKey::Facet(key.facet)),
                status,
                Some(key),
                diagnostic,
            );
        } else {
            let targets = key.subject.targets();
            work = work.checked_sub(targets.len()).ok_or(MatrixError::Limit)?;
            for target in targets {
                let column = MatrixAxisKey::Target(target);
                if columns.contains_key(&column) {
                    include_value(
                        &mut values,
                        (row.clone(), column),
                        status,
                        Some(key),
                        diagnostic,
                    );
                }
            }
        }
    }
    if evidence {
        for (unresolved, facets) in unresolved_facets {
            let row = MatrixAxisKey::Unit(unresolved.unit.clone());
            let status = unresolved_status(unresolved.reason);
            work = work.checked_sub(facets.len()).ok_or(MatrixError::Limit)?;
            for facet in facets {
                include_value(
                    &mut values,
                    (row.clone(), MatrixAxisKey::Facet(facet)),
                    status,
                    None,
                    DiagnosticCode::from_number(501),
                );
            }
        }
    } else {
        for unresolved in universe.unresolved() {
            if unresolved.reason == UnresolvedReason::UnmatchedPolicy {
                continue;
            }
            let status = unresolved_status(unresolved.reason);
            let row = MatrixAxisKey::Unit(unresolved.unit.clone());
            if !rows.contains_key(&row) {
                continue;
            }
            work = work.checked_sub(columns.len()).ok_or(MatrixError::Limit)?;
            for column in columns.keys() {
                let MatrixAxisKey::Target(target) = column else {
                    continue;
                };
                if unresolved_affects(unresolved, target) {
                    include_value(
                        &mut values,
                        (row.clone(), column.clone()),
                        status,
                        None,
                        DiagnosticCode::from_number(501),
                    );
                }
            }
        }
    }
    generate_matrix(kind, rows, columns, values)
}

fn unresolved_status(reason: UnresolvedReason) -> MatrixStatus {
    if reason == UnresolvedReason::NotApplicable {
        MatrixStatus::NotApplicable
    } else {
        MatrixStatus::Unknown
    }
}

fn unresolved_affects(coordinate: &UnresolvedCoordinate, target: &TargetId) -> bool {
    if coordinate.reason == UnresolvedReason::NotApplicable {
        coordinate
            .subject
            .as_ref()
            .is_none_or(|subject| match subject {
                ScopeSubject::CheckedProvider(scope) => scope.dependers().contains(target),
                ScopeSubject::Scenario(scope) => scope.participation().contains_key(target),
                _ => subject.participates(target),
            })
    } else {
        crate::conformance::unresolved_blocks(coordinate, target)
    }
}

fn include_value(
    values: &mut BTreeMap<(MatrixAxisKey, MatrixAxisKey), MatrixValue>,
    coordinate: (MatrixAxisKey, MatrixAxisKey),
    status: MatrixStatus,
    obligation: Option<&ObligationKey>,
    diagnostic: Option<DiagnosticCode>,
) {
    let rank = |status| match status {
        MatrixStatus::NotApplicable => 0,
        MatrixStatus::Pass => 1,
        MatrixStatus::Conditional => 2,
        MatrixStatus::Missing => 3,
        MatrixStatus::Stale => 4,
        MatrixStatus::Fail => 5,
        MatrixStatus::Unstable => 6,
        MatrixStatus::Unknown => 7,
    };
    let value = values.entry(coordinate).or_insert_with(|| MatrixValue {
        status,
        ..MatrixValue::default()
    });
    if rank(status) > rank(value.status) {
        value.status = status;
    }
    if let Some(key) = obligation {
        value.obligations.insert(key.clone());
    }
    if !matches!(
        status,
        MatrixStatus::NotApplicable | MatrixStatus::Pass | MatrixStatus::Conditional
    ) {
        value.diagnostics.extend(diagnostic);
    }
}

impl From<FacetStatus> for MatrixStatus {
    fn from(status: FacetStatus) -> Self {
        match status {
            FacetStatus::NotApplicable => Self::NotApplicable,
            FacetStatus::Satisfied => Self::Pass,
            FacetStatus::Waived => Self::Conditional,
            FacetStatus::Failed => Self::Fail,
            FacetStatus::Stale => Self::Stale,
            FacetStatus::Missing => Self::Missing,
            FacetStatus::Unstable => Self::Unstable,
            FacetStatus::Unknown => Self::Unknown,
        }
    }
}

/// Enumerates a release or exposure view's exact display coordinates.
/// This operation supplies no observations or assurance verdicts.
pub fn prepare_release_matrix(
    kind: MatrixKind,
    universe: &RequiredUniverse,
    unit: Option<&UnitId>,
    target: Option<&TargetId>,
) -> Result<Matrix, MatrixError> {
    let required_targets = universe.policy().required_targets();
    let unit_membership = unit.filter(|_| kind == MatrixKind::Release).map(|unit| {
        let participating: BTreeSet<_> = universe
            .coordinates()
            .iter()
            .filter(|key| &key.unit == unit)
            .flat_map(|key| key.subject.targets())
            .collect();
        let unresolved: Vec<_> = universe
            .unresolved()
            .iter()
            .filter(|key| &key.unit == unit)
            .collect();
        (participating, unresolved)
    });
    if unit_membership.as_ref().is_some_and(|(_, unresolved)| {
        required_targets.len().saturating_mul(unresolved.len()) > crate::MAX_COMPLETE_COVERAGE_WORK
    }) {
        return Err(MatrixError::Limit);
    }
    let columns: BTreeMap<_, _> = required_targets
        .iter()
        .filter(|value| target.is_none_or(|target| *value == target))
        .filter(|value| {
            unit_membership
                .as_ref()
                .is_none_or(|(participating, unresolved)| {
                    participating.contains(*value)
                        || unresolved.iter().any(|key| unresolved_affects(key, value))
                })
        })
        .map(|target| {
            (
                MatrixAxisKey::Target(target.clone()),
                target.to_string().into_boxed_str(),
            )
        })
        .collect();
    let rows: BTreeMap<_, _> = match kind {
        MatrixKind::Release => {
            BTreeMap::from([(MatrixAxisKey::ReleaseGate, "Exact release gate".into())])
        }
        MatrixKind::Exposure => {
            let mut units: BTreeSet<_> = universe
                .coordinates()
                .iter()
                .map(|key| key.unit.clone())
                .chain(universe.unresolved().iter().map(|value| value.unit.clone()))
                .collect();
            for binding in universe.context.graph.bindings().values() {
                if !universe
                    .policy()
                    .required_targets()
                    .contains(binding.target())
                {
                    continue;
                }
                for exposure in binding.exposures() {
                    let surface = UnitId::new(exposure.surface().as_str())
                        .map_err(|_| MatrixError::UnresolvedRequirement)?;
                    units.insert(surface);
                }
            }
            units
                .into_iter()
                .filter(|value| unit.is_none_or(|unit| value == unit))
                .map(|unit| {
                    (
                        MatrixAxisKey::Unit(unit.clone()),
                        unit.to_string().into_boxed_str(),
                    )
                })
                .collect()
        }
        _ => return Err(MatrixError::UnsupportedResolutionKind),
    };
    generate_matrix(kind, rows, columns, BTreeMap::new())
}

/// Generates a complete stable matrix from explicit required axes and known values.
pub fn generate_matrix(
    kind: MatrixKind,
    rows: BTreeMap<MatrixAxisKey, Box<str>>,
    columns: BTreeMap<MatrixAxisKey, Box<str>>,
    values: BTreeMap<(MatrixAxisKey, MatrixAxisKey), MatrixValue>,
) -> Result<Matrix, MatrixError> {
    if rows.is_empty() || columns.is_empty() {
        return Err(MatrixError::EmptyAxis);
    }
    if rows.values().any(|label| label.is_empty()) || columns.values().any(|label| label.is_empty())
    {
        return Err(MatrixError::EmptyLabel);
    }
    if rows.len().saturating_mul(columns.len()) > crate::MAX_COMPLETE_COVERAGE_WORK {
        return Err(MatrixError::Limit);
    }
    if values
        .keys()
        .any(|(row, column)| !rows.contains_key(row) || !columns.contains_key(column))
    {
        return Err(MatrixError::ValueOutsideAxes);
    }

    let row_axes: Vec<_> = rows
        .iter()
        .map(|(key, label)| MatrixAxis {
            key: key.clone(),
            label: label.clone(),
        })
        .collect();
    let column_axes: Vec<_> = columns
        .iter()
        .map(|(key, label)| MatrixAxis {
            key: key.clone(),
            label: label.clone(),
        })
        .collect();
    let mut cells = Vec::with_capacity(row_axes.len().saturating_mul(column_axes.len()));
    for row in rows.keys() {
        for column in columns.keys() {
            cells.push(MatrixCell {
                row: row.clone(),
                column: column.clone(),
                value: values
                    .get(&(row.clone(), column.clone()))
                    .cloned()
                    .unwrap_or_default(),
            });
        }
    }
    Ok(Matrix {
        kind,
        rows: row_axes,
        columns: column_axes,
        cells,
    })
}

/// Matrix construction failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MatrixError {
    /// A required axis was empty.
    EmptyAxis,
    /// An axis label was empty.
    EmptyLabel,
    /// A value named a coordinate outside the required axes.
    ValueOutsideAxes,
    /// The evaluated resolution does not describe this matrix family.
    UnsupportedResolutionKind,
    /// The complete Cartesian view exceeds its work bound.
    Limit,
    /// A retained unresolved coordinate lacks its frozen requirement definition.
    UnresolvedRequirement,
    /// An assessed verdict belongs to a different or unavailable frozen scope.
    ForeignAssessmentContext,
}

impl Display for MatrixError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for MatrixError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn every_view_is_complete_and_stably_row_major() -> Result<(), Box<dyn Error>> {
        let web = MatrixAxisKey::Target(TargetId::new("web")?);
        let ios = MatrixAxisKey::Target(TargetId::new("ios")?);
        let behavior = MatrixAxisKey::Facet(Facet::Behavior);
        let structure = MatrixAxisKey::Facet(Facet::Structure);
        let rows = BTreeMap::from([
            (web.clone(), Box::from("Web")),
            (ios.clone(), Box::from("iOS")),
        ]);
        let columns = BTreeMap::from([
            (structure.clone(), Box::from("Structure")),
            (behavior.clone(), Box::from("Behavior")),
        ]);
        let values = BTreeMap::from([(
            (web.clone(), behavior.clone()),
            MatrixValue {
                status: MatrixStatus::Pass,
                ..MatrixValue::default()
            },
        )]);

        for kind in [
            MatrixKind::Exposure,
            MatrixKind::Conformance,
            MatrixKind::Evidence,
            MatrixKind::Release,
            MatrixKind::Equivalence,
        ] {
            let matrix = generate_matrix(kind, rows.clone(), columns.clone(), values.clone())?;
            assert_eq!(
                matrix.rows.iter().map(|axis| &axis.key).collect::<Vec<_>>(),
                vec![&ios, &web]
            );
            assert_eq!(
                matrix
                    .columns
                    .iter()
                    .map(|axis| &axis.key)
                    .collect::<Vec<_>>(),
                vec![&structure, &behavior]
            );
            assert_eq!(matrix.cells.len(), 4);
            assert_eq!(matrix.cells[0].row, ios);
            assert_eq!(matrix.cells[0].column, structure);
            assert_eq!(matrix.cells[0].value.status, MatrixStatus::Unknown);
            assert_eq!(matrix.cells[2].row, web);
            assert_eq!(matrix.cells[3].row, web);
            assert_eq!(matrix.cells[3].column, behavior);
            assert_eq!(matrix.cells[3].value.status, MatrixStatus::Pass);
        }
        Ok(())
    }

    #[test]
    fn invalid_or_partial_preparation_fails_or_remains_explicit() -> Result<(), Box<dyn Error>> {
        let row = MatrixAxisKey::Unit(UnitId::new("account.create")?);
        let column = MatrixAxisKey::Facet(Facet::Behavior);
        assert_eq!(
            generate_matrix(
                MatrixKind::Conformance,
                BTreeMap::new(),
                BTreeMap::new(),
                BTreeMap::new()
            ),
            Err(MatrixError::EmptyAxis)
        );
        let outside = MatrixAxisKey::Target(TargetId::new("web")?);
        assert_eq!(
            generate_matrix(
                MatrixKind::Conformance,
                BTreeMap::from([(row.clone(), Box::from("Account"))]),
                BTreeMap::from([(column.clone(), Box::from("Behavior"))]),
                BTreeMap::from([((outside, column), MatrixValue::default())]),
            ),
            Err(MatrixError::ValueOutsideAxes)
        );
        Ok(())
    }
}
