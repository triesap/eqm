//! Conservative affected-set analysis over explicit reverse indexes.

use crate::{ObligationKey, SemanticChange, SemanticFieldClass};
use eqm_domain::{TargetId, UnitId};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// One changed repository path and its optional known target classification.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ChangedFile {
    /// Normalized repository-relative path.
    pub path: Box<str>,
    /// Target containing the path, when classification is complete.
    pub target: Option<TargetId>,
}

/// Explicit finalized-graph reverse indexes consumed by affected analysis.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AffectedIndexes {
    /// Every workspace unit.
    pub all_units: BTreeSet<UnitId>,
    /// Every derived obligation.
    pub all_obligations: BTreeSet<ObligationKey>,
    /// Direct reverse dependency and fragment-consumer edges.
    pub unit_dependents: BTreeMap<UnitId, BTreeSet<UnitId>>,
    /// Obligations derived from each unit.
    pub unit_obligations: BTreeMap<UnitId, BTreeSet<ObligationKey>>,
    /// Units bound to each target.
    pub target_units: BTreeMap<TargetId, BTreeSet<UnitId>>,
    /// Artifact paths mapped to their bound units.
    pub artifact_units: BTreeMap<Box<str>, BTreeSet<UnitId>>,
    /// Source roots mapped to obligations for each consuming target.
    pub source_root_obligations: BTreeMap<Box<str>, BTreeSet<ObligationKey>>,
    /// Exact authored authority paths mapped to the obligations that use them.
    pub authority_path_obligations: BTreeMap<Box<str>, BTreeSet<ObligationKey>>,
    /// Known authority paths that lack a complete dependency classification.
    pub unclassified_authority_paths: BTreeSet<Box<str>>,
    /// Exact semantic coordinates with additional affected units.
    pub semantic_units: BTreeMap<crate::SemanticCoordinate, BTreeSet<UnitId>>,
    /// Exact semantic coordinates with directly affected obligations.
    pub semantic_obligations: BTreeMap<crate::SemanticCoordinate, BTreeSet<ObligationKey>>,
}

/// Deterministic conservative affected result.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AffectedSet {
    /// Every potentially affected unit.
    pub units: BTreeSet<UnitId>,
    /// Every potentially affected obligation.
    pub obligations: BTreeSet<ObligationKey>,
    /// Whether a conservative fallback expanded the result.
    pub conservative: bool,
    /// Every observed reason that required expanding the selection.
    pub fallback_reasons: BTreeSet<AffectedFallbackReason>,
}

/// A dependency or source uncertainty that expanded affected selection.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum AffectedFallbackReason {
    /// A known authority path lacked a complete association.
    IncompleteAuthority,
    /// A dependency was only classified at target level.
    TargetOnly,
    /// A change path had no known association.
    UnmappedPath,
    /// A graph change had no known association.
    UnmappedSemanticChange,
    /// The index did not provide the complete set of associated obligations.
    IncompleteObligationIndex,
    /// Baseline dependency authority was removed or reassigned.
    RemovedDependency,
    /// Git reported a deletion, including a possible rename source.
    DeletedOrRenamedPath,
    /// Git reported an uncertain change such as a path type change or conflict.
    UnclassifiedGitChange,
    /// A Git path could not be represented as a portable repository path.
    UnrepresentableGitPath,
}

impl AffectedFallbackReason {
    /// Returns the stable explanation, without including repository path text.
    #[must_use]
    pub const fn explanation(self) -> &'static str {
        match self {
            Self::IncompleteAuthority => "an authority dependency is only partially indexed",
            Self::TargetOnly => "a changed path is only classified at target level",
            Self::UnmappedPath => "a changed path has no known owner",
            Self::UnmappedSemanticChange => "a semantic change has no known impact association",
            Self::IncompleteObligationIndex => "the obligation index is incomplete or inconsistent",
            Self::RemovedDependency => "a baseline dependency was removed or reassigned",
            Self::DeletedOrRenamedPath => "Git reported a deletion or the old side of a rename",
            Self::UnclassifiedGitChange => "Git reported an unclassified change",
            Self::UnrepresentableGitPath => "Git reported a path outside the portable path model",
        }
    }
}

impl AffectedSet {
    fn record_fallback(&mut self, reason: AffectedFallbackReason) {
        self.conservative = true;
        self.fallback_reasons.insert(reason);
    }

    /// Expands the selection to the complete indexed universe.
    pub fn include_all(&mut self, indexes: &AffectedIndexes, reason: AffectedFallbackReason) {
        self.record_fallback(reason);
        self.units.extend(indexes.all_units.iter().cloned());
        self.obligations
            .extend(indexes.all_obligations.iter().cloned());
    }
}

/// Computes affected units and obligations from changed files and semantic changes.
#[must_use]
pub fn analyze_affected_set(
    indexes: &AffectedIndexes,
    changed_files: &BTreeSet<ChangedFile>,
    semantic_changes: &[SemanticChange],
) -> AffectedSet {
    use AffectedFallbackReason as Fallback;

    let mut result = AffectedSet::default();

    for changed in changed_files {
        let path = changed.path.as_ref();
        if indexes.unclassified_authority_paths.contains(path) {
            result.include_all(indexes, Fallback::IncompleteAuthority);
            continue;
        }
        let mut classified = false;
        if let Some(units) = indexes
            .artifact_units
            .get(path)
            .filter(|units| !units.is_empty())
        {
            classified = true;
            result.units.extend(units.iter().cloned());
        }
        let roots = path.match_indices('/').map(|(end, _)| &path[..end]);
        for obligations in roots
            .chain(std::iter::once(path))
            .filter_map(|root| indexes.source_root_obligations.get(root))
            .chain(indexes.authority_path_obligations.get(path))
            .filter(|obligations| !obligations.is_empty())
        {
            classified = true;
            result.obligations.extend(obligations.iter().cloned());
        }
        if !classified {
            if let Some(units) = changed
                .target
                .as_ref()
                .and_then(|target| indexes.target_units.get(target))
                .filter(|units| !units.is_empty())
            {
                result.record_fallback(Fallback::TargetOnly);
                result.units.extend(units.iter().cloned());
            } else {
                result.include_all(indexes, Fallback::UnmappedPath);
            }
        }
    }

    for change in semantic_changes {
        if change.coordinate.class == SemanticFieldClass::Metadata {
            continue;
        }
        let mut classified = false;
        if let Some(units) = indexes
            .semantic_units
            .get(&change.coordinate)
            .filter(|units| !units.is_empty())
        {
            classified = true;
            result.units.extend(units.iter().cloned());
        }
        if let Some(obligations) = indexes
            .semantic_obligations
            .get(&change.coordinate)
            .filter(|obligations| !obligations.is_empty())
        {
            classified = true;
            result.obligations.extend(obligations.iter().cloned());
        }
        if let Some(unit) = change
            .coordinate
            .unit
            .as_ref()
            .filter(|unit| indexes.all_units.contains(*unit))
        {
            classified = true;
            result.units.insert(unit.clone());
        }
        if let Some(units) = change
            .coordinate
            .target
            .as_ref()
            .and_then(|target| indexes.target_units.get(target))
            .filter(|units| !units.is_empty())
        {
            classified = true;
            result.units.extend(units.iter().cloned());
        }
        if !classified {
            result.include_all(indexes, Fallback::UnmappedSemanticChange);
        }
    }

    expand_dependents(indexes, &mut result.units);
    let complete_units = indexes.all_obligations.iter().all(|key| {
        !result.units.contains(&key.unit)
            || indexes
                .unit_obligations
                .get(&key.unit)
                .is_some_and(|indexed| indexed.contains(key))
    });
    if !complete_units {
        result.units.clear();
        result.obligations.clear();
        result.include_all(indexes, Fallback::IncompleteObligationIndex);
        return result;
    }
    for unit in &result.units {
        if let Some(obligations) = indexes.unit_obligations.get(unit) {
            result.obligations.extend(obligations.iter().cloned());
        }
    }
    if !result.obligations.is_subset(&indexes.all_obligations) {
        result.units.clear();
        result.obligations.clear();
        result.include_all(indexes, Fallback::IncompleteObligationIndex);
        return result;
    }
    result
        .units
        .extend(result.obligations.iter().map(|key| key.unit.clone()));
    result
}

fn expand_dependents(indexes: &AffectedIndexes, units: &mut BTreeSet<UnitId>) {
    let mut pending: VecDeque<_> = units.iter().cloned().collect();
    while let Some(unit) = pending.pop_front() {
        if let Some(dependents) = indexes.unit_dependents.get(&unit) {
            for dependent in dependents {
                if units.insert(dependent.clone()) {
                    pending.push_back(dependent.clone());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ScopeSubject, SemanticChangeKind, SemanticCoordinate, SemanticValue};
    use eqm_domain::{Facet, FullRequirementId, PolicyId, Revision};
    use std::error::Error;

    fn unit(value: &str) -> Result<UnitId, Box<dyn Error>> {
        Ok(UnitId::new(value)?)
    }

    fn obligation(owner: &UnitId) -> Result<ObligationKey, Box<dyn Error>> {
        Ok(ObligationKey {
            policy: PolicyId::new("quality.default")?,
            policy_revision: Revision::new(1)?,
            profiles: BTreeMap::new(),
            unit: owner.clone(),
            requirement: FullRequirementId::new(format!("{owner}#works"))?,
            subject: ScopeSubject::Target(TargetId::new("web")?),
            facet: Facet::Behavior,
            release_context: None,
            release_record_digest: None,
        })
    }

    fn change(
        unit: Option<UnitId>,
        target: Option<TargetId>,
        class: SemanticFieldClass,
    ) -> SemanticChange {
        SemanticChange {
            coordinate: SemanticCoordinate {
                unit,
                requirement: None,
                target,
                facet: None,
                class,
                field: "value".into(),
            },
            kind: SemanticChangeKind::Added,
            before: None,
            after: Some(SemanticValue::Opaque("changed".into())),
        }
    }

    fn indexes() -> Result<(AffectedIndexes, UnitId, UnitId, UnitId), Box<dyn Error>> {
        let core = unit("account.create.flow.core")?;
        let form = unit("account.create.flow.form")?;
        let admin = unit("admin.manage.flow.panel")?;
        let core_obligation = obligation(&core)?;
        let form_obligation = obligation(&form)?;
        let admin_obligation = obligation(&admin)?;
        Ok((
            AffectedIndexes {
                all_units: BTreeSet::from([core.clone(), form.clone(), admin.clone()]),
                all_obligations: BTreeSet::from([
                    core_obligation.clone(),
                    form_obligation.clone(),
                    admin_obligation.clone(),
                ]),
                unit_dependents: BTreeMap::from([(core.clone(), BTreeSet::from([form.clone()]))]),
                unit_obligations: BTreeMap::from([
                    (core.clone(), BTreeSet::from([core_obligation])),
                    (form.clone(), BTreeSet::from([form_obligation])),
                    (admin.clone(), BTreeSet::from([admin_obligation])),
                ]),
                target_units: BTreeMap::from([(
                    TargetId::new("web")?,
                    BTreeSet::from([core.clone(), form.clone()]),
                )]),
                artifact_units: BTreeMap::from([(
                    Box::from("src/core.rs"),
                    BTreeSet::from([core.clone()]),
                )]),
                source_root_obligations: BTreeMap::new(),
                authority_path_obligations: BTreeMap::new(),
                unclassified_authority_paths: BTreeSet::new(),
                semantic_units: BTreeMap::new(),
                semantic_obligations: BTreeMap::new(),
            },
            core,
            form,
            admin,
        ))
    }

    #[test]
    fn mapped_files_are_precise_and_expand_transitive_dependents() -> Result<(), Box<dyn Error>> {
        let (indexes, core, form, _) = indexes()?;
        let result = analyze_affected_set(
            &indexes,
            &BTreeSet::from([ChangedFile {
                path: "src/core.rs".into(),
                target: Some(TargetId::new("web")?),
            }]),
            &[],
        );
        assert_eq!(result.units, BTreeSet::from([core, form]));
        assert_eq!(result.obligations.len(), 2);
        assert!(!result.conservative);
        Ok(())
    }

    #[test]
    fn unmapped_target_and_repository_files_fail_conservatively_open() -> Result<(), Box<dyn Error>>
    {
        let (indexes, core, form, admin) = indexes()?;
        let target = analyze_affected_set(
            &indexes,
            &BTreeSet::from([ChangedFile {
                path: "src/new.rs".into(),
                target: Some(TargetId::new("web")?),
            }]),
            &[],
        );
        assert_eq!(target.units, BTreeSet::from([core.clone(), form]));
        assert!(target.conservative);
        let global = analyze_affected_set(
            &indexes,
            &BTreeSet::from([ChangedFile {
                path: "workspace.toml".into(),
                target: None,
            }]),
            &[],
        );
        assert_eq!(
            global.units,
            BTreeSet::from([core, unit("account.create.flow.form")?, admin])
        );
        assert_eq!(global.obligations, indexes.all_obligations);
        assert!(global.conservative);
        Ok(())
    }

    #[test]
    fn semantic_changes_never_omit_coordinate_or_fallback_obligations() -> Result<(), Box<dyn Error>>
    {
        let (indexes, core, form, admin) = indexes()?;
        let direct = analyze_affected_set(
            &indexes,
            &BTreeSet::new(),
            &[change(
                Some(core.clone()),
                None,
                SemanticFieldClass::Requirement,
            )],
        );
        assert_eq!(direct.units, BTreeSet::from([core, form]));
        assert_eq!(direct.obligations.len(), 2);

        let authority = analyze_affected_set(
            &indexes,
            &BTreeSet::new(),
            &[change(None, None, SemanticFieldClass::Evidence)],
        );
        assert_eq!(authority.units, indexes.all_units);
        assert_eq!(authority.obligations, indexes.all_obligations);
        assert!(authority.conservative);

        let metadata = analyze_affected_set(
            &indexes,
            &BTreeSet::new(),
            &[change(None, None, SemanticFieldClass::Metadata)],
        );
        assert_eq!(metadata, AffectedSet::default());
        assert!(indexes.all_units.contains(&admin));
        Ok(())
    }

    #[test]
    fn a_classified_path_with_no_reverse_index_keeps_the_complete_scope()
    -> Result<(), Box<dyn Error>> {
        let (mut indexes, core, _, _) = indexes()?;
        let web = TargetId::new("web")?;
        let mut missing = obligation(&core)?;
        missing.facet = Facet::Accessibility;
        assert!(indexes.all_obligations.insert(missing));
        indexes.target_units.remove(&web);
        indexes
            .source_root_obligations
            .insert("authored".into(), BTreeSet::from([obligation(&core)?]));
        indexes
            .unclassified_authority_paths
            .insert("authored/mixed.toml".into());
        let changed = ChangedFile {
            path: "src/new.rs".into(),
            target: Some(web.clone()),
        };
        for affected in [
            analyze_affected_set(&indexes, &BTreeSet::from([changed]), &[]),
            analyze_affected_set(
                &indexes,
                &BTreeSet::new(),
                &[change(None, Some(web), SemanticFieldClass::Target)],
            ),
            analyze_affected_set(
                &indexes,
                &BTreeSet::from([ChangedFile {
                    path: "authored/mixed.toml".into(),
                    target: None,
                }]),
                &[],
            ),
            analyze_affected_set(
                &indexes,
                &BTreeSet::from([ChangedFile {
                    path: "src/core.rs".into(),
                    target: None,
                }]),
                &[],
            ),
        ] {
            assert_eq!(affected.units, indexes.all_units);
            assert_eq!(affected.obligations, indexes.all_obligations);
            assert!(affected.conservative);
        }
        Ok(())
    }
}
