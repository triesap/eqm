//! Read-only semantic and affected projections from prepared application graphs.

use super::PreparedDevelopmentDecision;
use crate::{PreparedObligationIdentities, PreparedObligations, PreparedSession};
use eqm_domain::{RepoPath, Revision, TargetId, UnitId};
use eqm_engine::{
    AffectedIndexes, ChangedFile, SemanticCoordinate, SemanticFieldClass, SemanticProjection,
    SemanticValue, analyze_affected_set, classify_diffs,
};
use eqm_manifest::{
    project_binding, project_capability, project_fragment, project_journey, project_policy,
    project_profile, project_runner, project_surface, project_target, project_waiver,
};
use eqm_protocol::{AffectedResultDto, CommandIdentity};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

impl PreparedDevelopmentDecision<'_> {
    /// Projects a supplied exact baseline and paths against the retained scope.
    pub fn affected_view(
        &self,
        baseline: &PreparedSession,
        paths: BTreeSet<String>,
    ) -> Result<AffectedResultDto, Box<dyn Error>> {
        project_affected(
            self.workspace,
            baseline,
            &self.scope,
            &self.identities,
            paths,
        )
    }
}

/// Computes the affected set without reloading a graph or acquiring source paths.
pub fn project_affected(
    current: &PreparedSession,
    baseline: &PreparedSession,
    scope: &PreparedObligations<'_>,
    identities: &PreparedObligationIdentities,
    paths: BTreeSet<String>,
) -> Result<AffectedResultDto, Box<dyn Error>> {
    let indexes = indexes(current, scope.derivation());
    let changed_files = paths
        .iter()
        .map(|path| {
            let path = RepoPath::new(path)?;
            Ok(ChangedFile {
                target: classify_target(current.finalized().graph(), &path),
                path: path.to_string().into_boxed_str(),
            })
        })
        .collect::<Result<BTreeSet<_>, Box<dyn Error>>>()?;
    let semantic = classify_diffs(
        &semantic_projection(baseline),
        &semantic_projection(current),
    );
    let affected = analyze_affected_set(&indexes, &changed_files, &semantic);
    let result = AffectedResultDto {
        kind: CommandIdentity::Affected,
        baseline_digest: baseline.workspace_digest().to_string(),
        changed_paths: paths,
        units: affected.units.iter().map(ToString::to_string).collect(),
        obligations: affected
            .obligations
            .iter()
            .map(|key| {
                Ok(identities
                    .identities()
                    .get(key)
                    .ok_or("affected obligation")?
                    .reference())
            })
            .collect::<Result<_, Box<dyn Error>>>()?,
        conservative: affected.conservative,
    };
    Ok(result)
}

fn indexes(
    session: &PreparedSession,
    derived: &eqm_engine::ObligationDerivation,
) -> AffectedIndexes {
    let graph = session.finalized().graph();
    let all_obligations = derived.obligations.keys().cloned().collect::<BTreeSet<_>>();
    let all_units = all_obligations
        .iter()
        .map(|key| key.unit.clone())
        .collect::<BTreeSet<_>>();
    let mut unit_obligations = BTreeMap::<UnitId, BTreeSet<_>>::new();
    for key in &all_obligations {
        unit_obligations
            .entry(key.unit.clone())
            .or_default()
            .insert(key.clone());
    }
    let mut target_units = BTreeMap::<TargetId, BTreeSet<UnitId>>::new();
    let mut artifact_units = BTreeMap::<Box<str>, BTreeSet<UnitId>>::new();
    for binding in graph.bindings().values() {
        target_units
            .entry(binding.target().clone())
            .or_default()
            .insert(binding.unit().clone());
        for artifact in binding.artifacts().values().values() {
            artifact_units
                .entry(artifact.path().to_string().into_boxed_str())
                .or_default()
                .insert(binding.unit().clone());
        }
    }
    let mut unit_dependents = BTreeMap::<UnitId, BTreeSet<UnitId>>::new();
    for journey in graph.journeys().values() {
        for transition in journey.transitions() {
            if let (Ok(from), Ok(to)) = (
                UnitId::new(transition.from().as_str()),
                UnitId::new(transition.to().as_str()),
            ) {
                unit_dependents.entry(from).or_default().insert(to);
            }
        }
    }
    AffectedIndexes {
        all_units,
        all_obligations,
        unit_dependents,
        unit_obligations,
        target_units,
        artifact_units,
        semantic_units: BTreeMap::new(),
        semantic_obligations: BTreeMap::new(),
    }
}

fn classify_target(graph: &eqm_domain::WorkspaceGraph, path: &RepoPath) -> Option<TargetId> {
    graph
        .targets()
        .values()
        .filter(|target| {
            path.as_str() == target.root().as_str()
                || path
                    .as_str()
                    .strip_prefix(target.root().as_str())
                    .is_some_and(|suffix| suffix.starts_with('/'))
        })
        .max_by_key(|target| target.root().as_str().len())
        .map(|target| target.id().clone())
}

/// Projects prepared authored authority for exact semantic comparison.
pub fn semantic_projection(session: &PreparedSession) -> SemanticProjection {
    let graph = session.finalized().graph();
    let mut result = SemanticProjection::new();
    for value in graph.capabilities().values() {
        insert(
            &mut result,
            SemanticFieldClass::Entity,
            "capability",
            value.id().as_str(),
            None,
            project_capability(value),
        );
    }
    for value in graph.journeys().values() {
        insert(
            &mut result,
            SemanticFieldClass::Entity,
            "journey",
            value.id().as_str(),
            Some(value.revision()),
            project_journey(value),
        );
    }
    for value in graph.surfaces().values() {
        insert(
            &mut result,
            SemanticFieldClass::Requirement,
            "surface",
            value.id().as_str(),
            Some(value.revision()),
            project_surface(value),
        );
    }
    for value in graph.fragments().values() {
        insert(
            &mut result,
            SemanticFieldClass::Requirement,
            "fragment",
            value.id().as_str(),
            Some(value.revision()),
            project_fragment(value),
        );
    }
    for value in graph.targets().values() {
        insert(
            &mut result,
            SemanticFieldClass::Target,
            "target",
            value.id().as_str(),
            None,
            project_target(value),
        );
    }
    for value in graph.bindings().values() {
        insert(
            &mut result,
            SemanticFieldClass::Evidence,
            "binding",
            value.id().as_str(),
            Some(value.revision()),
            project_binding(value),
        );
    }
    for value in graph.policies().values() {
        insert(
            &mut result,
            SemanticFieldClass::OrderedPolicy,
            "policy",
            value.id().as_str(),
            Some(value.revision()),
            project_policy(value),
        );
    }
    for value in graph.profiles().values() {
        insert(
            &mut result,
            SemanticFieldClass::Entity,
            "profile",
            value.id().as_str(),
            Some(value.revision()),
            project_profile(value),
        );
    }
    for value in graph.runners().values() {
        insert(
            &mut result,
            SemanticFieldClass::Evidence,
            "runner",
            value.id().as_str(),
            Some(value.revision()),
            project_runner(value),
        );
    }
    for value in graph.waivers().values() {
        insert(
            &mut result,
            SemanticFieldClass::Waiver,
            "waiver",
            value.id().as_str(),
            Some(value.revision()),
            project_waiver(value),
        );
    }
    result
}

fn insert(
    projection: &mut SemanticProjection,
    class: SemanticFieldClass,
    kind: &str,
    id: &str,
    revision: Option<Revision>,
    value: Value,
) {
    let revision = revision.map_or_else(String::new, |value| format!("@{value}"));
    projection.insert(
        SemanticCoordinate {
            unit: None,
            requirement: None,
            target: None,
            facet: None,
            class,
            field: format!("{kind}:{id}{revision}").into_boxed_str(),
        },
        SemanticValue::Opaque(value.to_string().into_boxed_str()),
    );
}
