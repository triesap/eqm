//! Reverse dependencies from the exact prepared workspace and obligation set.

use super::{coordinate, impact_authority};
use crate::{PreparedObligationIdentities, PreparedSession};
use eqm_domain::{RunnerProgram, ScenarioSubject, TargetId, UnitId, WorkspaceGraph};
use eqm_engine::{
    AffectedIndexes, ObligationKey, ProviderScope, ScopeSubject, SemanticFieldClass as Class,
};
use std::collections::{BTreeMap, BTreeSet};

type Obligations = BTreeSet<ObligationKey>;

pub(super) fn build(
    session: &PreparedSession,
    identities: &PreparedObligationIdentities,
) -> AffectedIndexes {
    let graph = session.finalized().graph();
    let all_obligations: Obligations = identities.identities().keys().cloned().collect();
    let all_units = all_obligations.iter().map(|key| key.unit.clone()).collect();
    let target_obligations = target_index(graph, &all_obligations);
    let mut index = AffectedIndexes {
        all_units,
        all_obligations,
        ..AffectedIndexes::default()
    };
    for key in &index.all_obligations {
        index
            .unit_obligations
            .entry(key.unit.clone())
            .or_default()
            .insert(key.clone());
        index
            .semantic_obligations
            .entry(coordinate(
                Class::OrderedPolicy,
                "policy",
                key.policy.as_str(),
                Some(key.policy_revision),
            ))
            .or_default()
            .insert(key.clone());
        for (id, profile) in &key.profiles {
            index
                .semantic_obligations
                .entry(coordinate(
                    Class::Entity,
                    "profile",
                    id.as_str(),
                    Some(profile.revision()),
                ))
                .or_default()
                .insert(key.clone());
        }
    }
    for (id, obligations) in &target_obligations {
        index.target_units.insert(
            id.clone(),
            obligations.iter().map(|key| key.unit.clone()).collect(),
        );
        index.semantic_obligations.insert(
            coordinate(Class::Target, "target", id.as_str(), None),
            obligations.clone(),
        );
        for root in graph.owned_roots(id).into_iter().flatten() {
            index
                .source_root_obligations
                .entry(root.as_str().into())
                .or_default()
                .extend(obligations.iter().cloned());
        }
    }
    for component in graph.source_components().values() {
        let obligations = component
            .roots()
            .iter()
            .filter_map(|root| index.source_root_obligations.get(root.as_str()))
            .flatten()
            .cloned()
            .collect();
        index.semantic_obligations.insert(
            coordinate(
                Class::Entity,
                "source_component",
                component.id().as_str(),
                None,
            ),
            obligations,
        );
    }
    index_contracts(graph, &mut index);
    index_execution(graph, identities, &target_obligations, &mut index);
    for journey in graph.journeys().values() {
        for transition in journey.transitions() {
            if let (Ok(from), Ok(to)) = (
                UnitId::new(transition.from().as_str()),
                UnitId::new(transition.to().as_str()),
            ) {
                index.unit_dependents.entry(from).or_default().insert(to);
            }
        }
    }
    index_authored_paths(session, &mut index);
    index
}

fn target_index(
    graph: &WorkspaceGraph,
    obligations: &Obligations,
) -> BTreeMap<TargetId, Obligations> {
    let mut direct = BTreeMap::<TargetId, Obligations>::new();
    let mut unscoped = Obligations::new();
    for key in obligations {
        let targets = dependency_targets(&key.subject);
        if targets.is_empty() {
            unscoped.insert(key.clone());
        }
        for target in targets {
            direct.entry(target).or_default().insert(key.clone());
        }
    }
    let mut dependents = BTreeMap::<TargetId, BTreeSet<TargetId>>::new();
    for target in graph.targets().values() {
        for dependency in target.depends_on() {
            dependents
                .entry(dependency.clone())
                .or_default()
                .insert(target.id().clone());
        }
    }
    graph
        .targets()
        .keys()
        .map(|id| {
            let mut affected = unscoped.clone();
            let mut seen = BTreeSet::new();
            let mut pending = vec![id];
            while let Some(target) = pending.pop() {
                if seen.insert(target) {
                    affected.extend(direct.get(target).into_iter().flatten().cloned());
                    pending.extend(dependents.get(target).into_iter().flatten());
                }
            }
            (id.clone(), affected)
        })
        .collect()
}

fn dependency_targets(subject: &ScopeSubject) -> BTreeSet<TargetId> {
    let mut targets = subject.targets();
    match subject {
        ScopeSubject::Scenario(scope) => {
            targets.extend(scope.participants().iter().filter_map(|participant| {
                match participant.subject() {
                    ScenarioSubject::Target(target) => Some(target.clone()),
                    ScenarioSubject::Provider(_) => None,
                }
            }));
            for provider in scope.provider_dependencies().values() {
                targets.extend(provider_targets(provider).cloned());
            }
        }
        ScopeSubject::CheckedProvider(provider) => {
            targets.extend(provider_targets(provider).cloned());
        }
        _ => {}
    }
    targets
}

fn provider_targets(provider: &ProviderScope) -> impl Iterator<Item = &TargetId> {
    provider
        .assignments()
        .iter()
        .chain(provider.dependers())
        .chain(
            provider
                .dependencies()
                .iter()
                .flat_map(|(from, to)| [from, to]),
        )
}

fn index_contracts(graph: &WorkspaceGraph, index: &mut AffectedIndexes) {
    let mut by_owner = BTreeMap::<&str, Obligations>::new();
    for key in &index.all_obligations {
        by_owner
            .entry(key.requirement.owner())
            .or_default()
            .insert(key.clone());
    }
    for surface in graph.surfaces().values() {
        let Some(obligations) = by_owner.get(surface.id().as_str()) else {
            continue;
        };
        index.semantic_obligations.insert(
            coordinate(
                Class::Requirement,
                "surface",
                surface.id().as_str(),
                Some(surface.revision()),
            ),
            obligations.clone(),
        );
        for fragment in surface.fragments() {
            index
                .semantic_obligations
                .entry(coordinate(
                    Class::Requirement,
                    "fragment",
                    fragment.fragment().as_str(),
                    Some(fragment.revision()),
                ))
                .or_default()
                .extend(obligations.iter().cloned());
        }
    }
    for import in graph.imports().values() {
        let fragment = coordinate(
            Class::Requirement,
            "fragment",
            import.id.as_str(),
            Some(import.revision),
        );
        if let Some(obligations) = index.semantic_obligations.get(&fragment).cloned() {
            index.semantic_obligations.insert(
                coordinate(
                    Class::Evidence,
                    "import",
                    import.id.as_str(),
                    Some(import.revision),
                ),
                obligations,
            );
        }
    }
}

fn index_execution(
    graph: &WorkspaceGraph,
    identities: &PreparedObligationIdentities,
    targets: &BTreeMap<TargetId, Obligations>,
    index: &mut AffectedIndexes,
) {
    let mut runners = BTreeMap::<_, Obligations>::new();
    for binding in graph.bindings().values() {
        for artifact in binding.artifacts().values().values() {
            index
                .artifact_units
                .entry(artifact.path().as_str().into())
                .or_default()
                .insert(binding.unit().clone());
        }
        let obligations = targets
            .get(binding.target())
            .into_iter()
            .flatten()
            .filter(|key| &key.unit == binding.unit());
        for key in obligations {
            index
                .semantic_obligations
                .entry(coordinate(
                    Class::Evidence,
                    "binding",
                    binding.id().as_str(),
                    Some(binding.revision()),
                ))
                .or_default()
                .insert(key.clone());
            for spec in binding.evidence().values() {
                if let Some(runner) = spec.runner().filter(|_| {
                    spec.requirements().contains(&key.requirement)
                        && spec.facets().contains(&key.facet)
                }) {
                    runners
                        .entry(runner.clone())
                        .or_default()
                        .insert(key.clone());
                }
            }
        }
    }
    // The exact selections also link requirements inherited through fragments
    // or assigned to asymmetric subjects back to their evidence producer.
    if let Some(selections) = identities.universe().expected_selections() {
        for (key, expected) in selections {
            for selection in expected {
                let source = selection.source();
                let Some(binding) = graph.bindings().get(&source.binding) else {
                    continue;
                };
                index
                    .semantic_obligations
                    .entry(coordinate(
                        Class::Evidence,
                        "binding",
                        binding.id().as_str(),
                        Some(binding.revision()),
                    ))
                    .or_default()
                    .insert(key.clone());
                if let Some(runner) = binding
                    .evidence()
                    .get(&source.specification)
                    .and_then(|spec| spec.runner())
                {
                    runners
                        .entry(runner.clone())
                        .or_default()
                        .insert(key.clone());
                }
            }
        }
    }
    for runner in graph.runners().values() {
        let Some(obligations) = runners.get(runner.id()) else {
            continue;
        };
        index.semantic_obligations.insert(
            coordinate(
                Class::Evidence,
                "runner",
                runner.id().as_str(),
                Some(runner.revision()),
            ),
            obligations.clone(),
        );
        if let RunnerProgram::Repository(path) = runner.program() {
            index
                .authority_path_obligations
                .entry(path.as_str().into())
                .or_default()
                .extend(obligations.iter().cloned());
        }
    }
    // These are workspace-level dependencies in the current graph model.
    // No per-obligation adapter or trust assignment proves a smaller set.
    for lock in graph.adapter_locks().values() {
        let id = format!("{}@{}", lock.id, lock.version.as_str());
        index.semantic_obligations.insert(
            coordinate(Class::Evidence, "adapter_lock", &id, None),
            index.all_obligations.clone(),
        );
    }
    for (kind, _) in impact_authority(identities) {
        index.semantic_obligations.insert(
            coordinate(Class::Evidence, kind, "configuration", None),
            index.all_obligations.clone(),
        );
    }
}

fn index_authored_paths(session: &PreparedSession, index: &mut AffectedIndexes) {
    let sources = session.source_map();
    let mut mapped = BTreeSet::new();
    for (coordinate, obligations) in &index.semantic_obligations {
        let field = coordinate.field.as_ref();
        let source = sources.get_key_value(field).or_else(|| {
            let (entity, _) = field.rsplit_once('@')?;
            (entity.starts_with("surface:") || entity.starts_with("binding:"))
                .then(|| sources.get_key_value(entity))
                .flatten()
        });
        if let Some((key, path)) = source.filter(|_| !obligations.is_empty()) {
            mapped.insert(key);
            index
                .authority_path_obligations
                .entry(path.as_str().into())
                .or_default()
                .extend(obligations.iter().cloned());
        }
    }
    for (key, path) in sources {
        // Workspace configuration controls the selection and graph families
        // in addition to the target/component authorities attributed to it.
        if !mapped.contains(key)
            || key.starts_with("target:")
            || key.starts_with("source_component:")
        {
            index
                .unclassified_authority_paths
                .insert(path.as_str().into());
        }
    }
}
