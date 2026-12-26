//! Read-only semantic and affected projections from prepared application graphs.

use super::PreparedDevelopmentDecision;
use crate::source::DevelopmentPathChanges;
use crate::{
    PreparedObligationIdentities, PreparedObligations, PreparedSession, prepare_expected_selections,
};
use eqm_domain::{
    Diagnostic, DiagnosticCode, RepoPath, Revision, SchemaVersion, Severity, Sha256Digest,
};
use eqm_engine::{
    AffectedFallbackReason, ChangedFile, SemanticCoordinate, SemanticFieldClass,
    SemanticProjection, SemanticValue, analyze_affected_set, classify_diffs,
};
use eqm_manifest::{
    project_adapter_lock, project_binding, project_binding_v2, project_capability,
    project_fragment, project_import_lock, project_journey, project_policy, project_profile,
    project_runner, project_source_component_v2, project_surface, project_target,
    project_target_configuration_v2, project_waiver,
};
use eqm_protocol::{AffectedResultDto, CommandIdentity};
use serde_json::Value;
use std::collections::BTreeSet;
use std::error::Error;

mod indexes;

/// An affected result with the reasons available to its presentation and plan consumers.
pub struct AffectedAnalysis {
    /// The standard, schema-stable affected result.
    pub result: AffectedResultDto,
    /// The reasons the result expanded beyond exact associations.
    pub fallback_reasons: BTreeSet<AffectedFallbackReason>,
}

impl AffectedAnalysis {
    /// Renders one path-safe, non-blocking report diagnostic per fallback reason.
    pub fn diagnostics(&self) -> Result<Vec<Diagnostic>, Box<dyn Error>> {
        self.fallback_reasons
            .iter()
            .map(|reason| {
                Ok(Diagnostic::new(
                    DiagnosticCode::from_number(504).ok_or("diagnostic code")?,
                    Severity::Note,
                    format!(
                        "Affected selection expanded because {}.",
                        reason.explanation()
                    ),
                    None,
                    Vec::new(),
                    None,
                )?)
            })
            .collect()
    }
}

impl PreparedDevelopmentDecision<'_> {
    /// Projects a supplied exact baseline and paths against the retained scope.
    pub fn affected_view(
        &self,
        baseline: &PreparedSession,
        paths: BTreeSet<String>,
    ) -> Result<AffectedResultDto, Box<dyn Error>> {
        Ok(self.affected_analysis(baseline, paths.into())?.result)
    }

    /// Projects the retained scope with the available Git or explicit path history.
    pub fn affected_analysis(
        &self,
        baseline: &PreparedSession,
        changes: DevelopmentPathChanges,
    ) -> Result<AffectedAnalysis, Box<dyn Error>> {
        analyze_prepared_impact(
            self.workspace,
            baseline,
            &self.scope,
            &self.identities,
            changes,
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
    Ok(analyze_prepared_impact(current, baseline, scope, identities, paths.into())?.result)
}

/// Computes affected work and fallback reasons from a prepared scope and path history.
pub fn analyze_prepared_impact(
    current: &PreparedSession,
    baseline: &PreparedSession,
    scope: &PreparedObligations<'_>,
    identities: &PreparedObligationIdentities,
    changes: DevelopmentPathChanges,
) -> Result<AffectedAnalysis, Box<dyn Error>> {
    if !scope.universe().matches_graph(current.finalized())
        || !identities.universe().matches_graph(current.finalized())
        || !scope
            .derivation()
            .obligations
            .keys()
            .eq(identities.identities().keys())
    {
        return Err("affected scope does not bind the prepared workspace".into());
    }
    let expected = prepare_expected_selections(
        current.finalized(),
        scope,
        identities.universe().expected_selections().cloned(),
    )?;
    if expected.universe() != identities.universe()
        || expected.evaluator_receipt() != identities.evaluator_receipt()
        || expected.trust_configuration() != identities.trust_configuration()
    {
        return Err("affected obligation identities do not bind the prepared scope".into());
    }
    let indexes = indexes::build(current, identities);
    let changed_files = changes
        .paths
        .iter()
        .map(|path| {
            let path = RepoPath::new(path)?;
            Ok(ChangedFile {
                target: None,
                path: path.to_string().into_boxed_str(),
            })
        })
        .collect::<Result<BTreeSet<_>, Box<dyn Error>>>()?;
    let mut current_projection = impact_projection(current)?;
    for (kind, digest) in impact_authority(identities) {
        insert(
            &mut current_projection,
            SemanticFieldClass::Evidence,
            kind,
            "configuration",
            None,
            Value::String(digest.to_string()),
        );
    }
    // The baseline session names authored graph authority. It does not carry
    // a checked evaluator receipt or trust grant for reuse in protected impact.
    let semantic = classify_diffs(&impact_projection(baseline)?, &current_projection);
    let old = baseline.finalized().graph();
    let new = current.finalized().graph();
    let mut affected = analyze_affected_set(&indexes, &changed_files, &semantic);
    for reason in changes.fallback_reasons {
        affected.include_all(&indexes, reason);
    }
    if old.providers() != new.providers()
        || old.scenarios() != new.scenarios()
        || old.cohorts() != new.cohorts()
        || old.participation() != new.participation()
        || old.extensions() != new.extensions()
        || old.adapters() != new.adapters()
    {
        affected.include_all(&indexes, AffectedFallbackReason::UnmappedSemanticChange);
    }
    if rewired_dependencies(old, new) {
        affected.include_all(&indexes, AffectedFallbackReason::RemovedDependency);
    }
    let result = AffectedResultDto {
        kind: CommandIdentity::Affected,
        baseline_digest: baseline.workspace_digest().to_string(),
        changed_paths: changes.paths,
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
    Ok(AffectedAnalysis {
        result,
        fallback_reasons: affected.fallback_reasons,
    })
}

fn rewired_dependencies(
    old: &eqm_domain::WorkspaceGraph,
    new: &eqm_domain::WorkspaceGraph,
) -> bool {
    // A current-only index cannot account for consumers of a removed edge.
    old.targets().iter().any(|(id, target)| {
        new.targets().get(id).is_none_or(|current| {
            !target.depends_on().is_subset(current.depends_on())
                || !target
                    .source_components()
                    .is_subset(current.source_components())
        })
    }) || old.source_components().iter().any(|(id, component)| {
        new.source_components()
            .get(id)
            .is_none_or(|current| !component.dependencies().is_subset(current.dependencies()))
    }) || old.bindings().iter().any(|(id, binding)| {
        new.bindings().get(id).is_none_or(|current| {
            binding.target() != current.target()
                || binding.unit() != current.unit()
                || binding.artifacts().values().iter().any(|(id, artifact)| {
                    current
                        .artifacts()
                        .values()
                        .get(id)
                        .is_none_or(|retained| retained.path() != artifact.path())
                })
                || binding
                    .evidence()
                    .keys()
                    .any(|id| !current.evidence().contains_key(id))
        })
    })
}

fn impact_projection(session: &PreparedSession) -> Result<SemanticProjection, Box<dyn Error>> {
    let graph = session.finalized().graph();
    let mut projection = semantic_projection(session);
    if session.semantic_graph_version() == SchemaVersion::V2 {
        for binding in graph.bindings().values() {
            insert(
                &mut projection,
                SemanticFieldClass::Evidence,
                "binding",
                binding.id().as_str(),
                Some(binding.revision()),
                project_binding_v2(binding)?,
            );
        }
        for target in graph.targets().values() {
            insert(
                &mut projection,
                SemanticFieldClass::Target,
                "target",
                target.id().as_str(),
                None,
                project_target_configuration_v2(target)?,
            );
        }
        for component in graph.source_components().values() {
            insert(
                &mut projection,
                SemanticFieldClass::Entity,
                "source_component",
                component.id().as_str(),
                None,
                project_source_component_v2(component)?,
            );
        }
    }
    for import in graph.imports().values() {
        insert(
            &mut projection,
            SemanticFieldClass::Evidence,
            "import",
            import.id.as_str(),
            Some(import.revision),
            project_import_lock(import),
        );
    }
    for lock in graph.adapter_locks().values() {
        let id = format!("{}@{}", lock.id, lock.version.as_str());
        insert(
            &mut projection,
            SemanticFieldClass::Evidence,
            "adapter_lock",
            &id,
            None,
            project_adapter_lock(lock),
        );
    }
    Ok(projection)
}

fn impact_authority(
    identities: &PreparedObligationIdentities,
) -> impl Iterator<Item = (&'static str, Sha256Digest)> {
    [
        (
            "trust",
            identities
                .trust_configuration()
                .map(|value| value.as_digest()),
        ),
        ("evaluator", identities.evaluator_receipt()),
    ]
    .into_iter()
    .filter_map(|(kind, digest)| digest.map(|digest| (kind, digest)))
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
    projection.insert(
        coordinate(class, kind, id, revision),
        SemanticValue::Opaque(value.to_string().into_boxed_str()),
    );
}

fn coordinate(
    class: SemanticFieldClass,
    kind: &str,
    id: &str,
    revision: Option<Revision>,
) -> SemanticCoordinate {
    let revision = revision.map_or_else(String::new, |value| format!("@{value}"));
    SemanticCoordinate {
        unit: None,
        requirement: None,
        target: None,
        facet: None,
        class,
        field: format!("{kind}:{id}{revision}").into_boxed_str(),
    }
}
