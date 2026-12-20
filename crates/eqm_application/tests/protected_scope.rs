//! Protected scope reduction and independently approved successor controls.

#[path = "support/configured_baseline.rs"]
mod configured_baseline;

use eqm_application::authority::{
    ApprovedAuthorityTransition, AuthorityError, AuthorityProvider, AuthorityRequest,
    BaselineMaterial, ProtectedAuthority, ProtectedAuthorityConfiguration,
};
use eqm_application::{
    PolicyReference, PolicySelectionRequest, PreparedSession, ProfileSelection,
    ProtectedPreparationError, SessionRequest, prepare, prepare_expected_selections,
    prepare_obligations_from_request, prepare_protected_obligations,
};
use eqm_domain::{
    CampaignId, DimensionId, EvidenceKind, ExpectedSelectionManifest, ExpectedSelectionSource,
    LogicalCaseId, PlanId, PolicyId, ProfileId, RequirementScenarioBindings, Revision,
    SelectionCountUnit, SymbolicValueId, TargetId,
};
use eqm_engine::{
    AuthorityOrigin, EvaluationMode, ExpectedSelectionMap, ProtectedScopeIssue, ScopeSubject,
    compare_protected_scope,
};
use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::Path;

const POLICY: &str = "eqm/policies/consumer.critical_flow.toml";
const SURFACE: &str = "eqm/contracts/auth.signup.identifier.toml";
const ANDROID_BINDING: &str = "eqm/bindings/android.auth_signup.toml";

fn copy_workspace(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_workspace(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn fixture(
    edit: impl FnOnce(&Path) -> Result<(), Box<dyn Error>>,
) -> Result<(tempfile::TempDir, PreparedSession), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    copy_workspace(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/android-ios"),
        root.path(),
    )?;
    fs::create_dir(root.path().join(".git"))?;
    edit(root.path())?;
    let session = prepare(
        &SessionRequest::new(None, "2026-01-01T00:00:00Z".parse()?),
        root.path(),
    )?;
    Ok((root, session))
}

fn replace(root: &Path, name: &str, find: &str, replacement: &str) -> std::io::Result<()> {
    let path = root.join(name);
    fs::write(&path, fs::read_to_string(&path)?.replace(find, replacement))
}

fn selection(revision: u64, region: &str) -> Result<PolicySelectionRequest, Box<dyn Error>> {
    Ok(PolicySelectionRequest::new(
        AuthorityOrigin::ProtectedBaseline,
        Some(PolicyReference::new(
            PolicyId::new("consumer.critical_flow")?,
            Some(Revision::new(revision)?),
        )),
        vec![ProfileSelection::new(
            ProfileId::new("audience.default")?,
            Some(Revision::new(1)?),
            vec![(
                DimensionId::new("region")?,
                Some(SymbolicValueId::new(region)?),
            )],
        )],
    ))
}

fn authority_material<'a>(
    session: &'a PreparedSession,
    scope: &'a RequirementScenarioBindings,
    revision: u64,
    cases: &[&str],
) -> Result<BaselineMaterial<'a>, Box<dyn Error>> {
    let selection = selection(revision, "us")?;
    let graph = session.finalized();
    let expected_selections: ExpectedSelectionMap = if cases.is_empty() {
        BTreeMap::new()
    } else {
        let prepared =
            prepare_obligations_from_request(graph, EvaluationMode::Release, &selection, None)?;
        let android = TargetId::new("android")?;
        let coordinate = prepared
            .universe()
            .coordinates()
            .iter()
            .find(|key| {
                key.requirement.local() == "email_default"
                    && key.subject == ScopeSubject::Target(android.clone())
            })
            .ok_or("test coordinate")?;
        let binding = graph
            .graph()
            .binding_for(&android, &coordinate.unit)
            .ok_or("test binding")?;
        let spec = binding
            .evidence()
            .values()
            .next()
            .ok_or("test specification")?;
        let source = ExpectedSelectionSource {
            binding: binding.id().clone(),
            binding_revision: binding.revision(),
            binding_digest: eqm_manifest::canonicalize_binding_v2(binding)?.digest(),
            specification: spec.id().clone(),
            specification_digest: eqm_manifest::canonicalize_evidence_spec_v2(spec)?.digest(),
            plan: PlanId::new("plan.scope_test")?,
            campaign: CampaignId::new("campaign.scope_test")?,
        };
        let manifest = ExpectedSelectionManifest::new(
            source,
            EvidenceKind::Test,
            SelectionCountUnit::LogicalTestCase,
            cases
                .iter()
                .map(|value| LogicalCaseId::new(*value))
                .collect::<Result<_, _>>()?,
            vec![],
            false,
        )?;
        BTreeMap::from([(coordinate.clone(), vec![manifest])])
    };
    Ok(BaselineMaterial {
        graph,
        scope_bindings: scope,
        selection,
        expected_selections,
    })
}

struct Operator<'a> {
    current: ProtectedAuthorityConfiguration,
    material: BaselineMaterial<'a>,
    transition: Option<(
        ProtectedAuthorityConfiguration,
        ProtectedAuthorityConfiguration,
        BaselineMaterial<'a>,
    )>,
}

impl AuthorityProvider for Operator<'_> {
    fn load_authority(
        &self,
        request: &AuthorityRequest,
    ) -> Result<ProtectedAuthority<'_>, AuthorityError> {
        let current = ProtectedAuthority::new(self.current.clone(), self.material.clone())
            .with_evaluator_observation(configured_baseline::observation(*request)?);
        let Some((from, to, material)) = &self.transition else {
            return Ok(current);
        };
        let revision = Revision::new(2).map_err(|_| AuthorityError::Invalid)?;
        Ok(current.with_transition(ApprovedAuthorityTransition::new(
            revision,
            from.clone(),
            to.clone(),
            material.clone(),
        )))
    }
}

#[test]
fn raising_the_floor_cannot_drop_work_without_an_exact_approved_transition()
-> Result<(), Box<dyn Error>> {
    let (_baseline_root, baseline) = fixture(|root| {
        replace(
            root,
            SURFACE,
            "level = \"required\"",
            "level = \"recommended\"",
        )?;
        replace(
            root,
            POLICY,
            "minimum_level = \"required\"",
            "minimum_level = \"recommended\"",
        )?;
        Ok(())
    })?;
    let (_successor_root, successor) = fixture(|root| {
        replace(
            root,
            SURFACE,
            "level = \"required\"",
            "level = \"recommended\"",
        )?;
        replace(root, POLICY, "revision = 1", "revision = 2")?;
        Ok(())
    })?;
    let request = AuthorityRequest::new(EvaluationMode::Release);
    let scope = RequirementScenarioBindings::new(vec![])?;
    let baseline = authority_material(&baseline, &scope, 1, &[])?;
    let successor = authority_material(&successor, &scope, 2, &[])?;
    let current = configured_baseline::configuration(request, &baseline)?;
    let next = configured_baseline::configuration(request, &successor)?;
    let mut provider = Operator {
        current: current.clone(),
        material: baseline.clone(),
        transition: None,
    };
    fn evaluate<'a>(
        provider: &'a Operator<'_>,
        successor: &BaselineMaterial<'_>,
    ) -> Result<eqm_application::PreparedObligations<'a>, ProtectedPreparationError> {
        prepare_protected_obligations(
            successor.graph,
            EvaluationMode::Release,
            &successor.selection,
            Some(provider),
            None,
        )
    }
    assert!(matches!(
        evaluate(&provider, &successor),
        Err(ProtectedPreparationError::CandidateMismatch)
    ));

    // Neither a stale predecessor nor a successor pinned to different material
    // can provide the authority for the candidate.
    for (from, to) in [
        (next.clone(), next.clone()),
        (current.clone(), current.clone()),
    ] {
        provider.transition = Some((from, to, successor.clone()));
        assert!(matches!(
            evaluate(&provider, &successor),
            Err(ProtectedPreparationError::Authority(
                AuthorityError::Invalid
            ))
        ));
    }
    let altered = BaselineMaterial {
        selection: selection(2, "eu")?,
        ..successor.clone()
    };
    provider.transition = Some((current.clone(), next.clone(), altered));
    assert!(matches!(
        evaluate(&provider, &successor),
        Err(ProtectedPreparationError::Authority(
            AuthorityError::Invalid
        ))
    ));
    let mut successor_evaluator = configured_baseline::evaluator_identity()?;
    successor_evaluator.version = eqm_domain::SelectorText::new("0.0.1-test")?;
    let new_pin = configured_baseline::configuration_with_evaluator(
        request,
        &successor,
        successor_evaluator,
    )?;
    provider.transition = Some((current.clone(), new_pin, successor.clone()));
    assert!(matches!(
        evaluate(&provider, &successor),
        Err(ProtectedPreparationError::Authority(
            AuthorityError::EvaluatorMismatch
        ))
    ));
    provider.transition = Some((current.clone(), next.clone(), successor.clone()));
    let prepared = evaluate(&provider, &successor)?;
    let record = prepared
        .applied_transition()
        .ok_or("missing approval record")?;
    assert_eq!(record.revision, Revision::new(2)?);
    assert_eq!(record.predecessor, current);
    assert_eq!(record.successor, next);
    assert!(record.issues.iter().any(|issue| matches!(
        issue,
        ProtectedScopeIssue::ObligationRemoved(key) if key.requirement.local() == "email_default"
    )));
    assert!(
        !prepared
            .universe()
            .coordinates()
            .iter()
            .any(|key| key.requirement.local() == "email_default")
    );
    Ok(())
}

#[test]
fn comparison_reports_target_requirement_participation_and_mapping_reductions()
-> Result<(), Box<dyn Error>> {
    let (_before_root, before) = fixture(|_| Ok(()))?;
    let (_after_root, after) = fixture(|root| {
        replace(
            root,
            POLICY,
            "required_targets = [\"android\", \"ios\"]",
            "required_targets = [\"android\"]",
        )?;
        replace(
            root,
            SURFACE,
            "level = \"required\"",
            "level = \"optional\"",
        )?;
        replace(
            root,
            "eqm/contracts/participation.signup.identifier.toml",
            "targets = [\"android\", \"ios\"]",
            "targets = [\"android\"]",
        )?;
        let binding = root.join(ANDROID_BINDING);
        let content = fs::read_to_string(&binding)?;
        let (retained, _) = content
            .split_once("[[evidence]]")
            .ok_or("missing fixture evidence")?;
        fs::write(binding, retained)?;
        Ok(())
    })?;
    let selected = selection(1, "us")?;
    let before = prepare_obligations_from_request(
        before.finalized(),
        EvaluationMode::Release,
        &selected,
        None,
    )?;
    let after = prepare_obligations_from_request(
        after.finalized(),
        EvaluationMode::Release,
        &selected,
        None,
    )?;
    let issues = compare_protected_scope(before.universe(), after.universe())?;
    assert!(issues.iter().any(|issue| matches!(issue, ProtectedScopeIssue::RequiredTargetRemoved(id) if id.as_str() == "ios")));
    assert!(issues.iter().any(|issue| matches!(issue, ProtectedScopeIssue::RequirementWeakened(id) if id.local() == "email_default")));
    assert!(issues.iter().any(|issue| matches!(issue, ProtectedScopeIssue::ParticipationChanged(id) if id.as_str() == "participation.signup.identifier")));
    assert!(issues.iter().any(|issue| matches!(issue, ProtectedScopeIssue::EvidenceMappingChanged(id) if id.as_str() == "binding.android.auth_signup")));
    Ok(())
}

#[test]
fn selected_case_removal_is_reported_when_the_obligation_and_mapping_survive()
-> Result<(), Box<dyn Error>> {
    let (_root, session) = fixture(|_| Ok(()))?;
    let scope = RequirementScenarioBindings::new(vec![])?;
    let baseline = authority_material(&session, &scope, 1, &["case.a", "case.b"])?;
    let successor = authority_material(&session, &scope, 1, &["case.a"])?;
    let request = AuthorityRequest::new(EvaluationMode::Release);
    let current = configured_baseline::configuration(request, &baseline)?;
    let next = configured_baseline::configuration(request, &successor)?;
    let provider = Operator {
        current: current.clone(),
        material: baseline,
        transition: Some((current, next, successor)),
    };
    let prepared = prepare_protected_obligations(
        session.finalized(),
        request.mode,
        &selection(1, "us")?,
        Some(&provider),
        None,
    )?;
    let record = prepared
        .applied_transition()
        .ok_or("missing approval record")?;
    assert!(
        matches!(record.issues.as_slice(), [ProtectedScopeIssue::ExpectedSelectionChanged(key)]
        if key.requirement.local() == "email_default")
    );
    let facts = prepare_expected_selections(session.finalized(), &prepared, None)?;
    assert_eq!(facts.digests().len(), 1);
    Ok(())
}

#[test]
fn inherited_risk_and_a_changed_runner_are_visible_under_the_same_coordinates()
-> Result<(), Box<dyn Error>> {
    fn risk_neutral_policy(root: &Path) -> std::io::Result<()> {
        replace(
            root,
            POLICY,
            "risk_classes = [\"high\", \"critical\"]",
            "facets = [\"behavior\"]",
        )
    }
    let (_base_root, base) = fixture(|root| risk_neutral_policy(root).map_err(Into::into))?;
    let (_equal_root, equal) = fixture(|root| {
        risk_neutral_policy(root)?;
        replace(
            root,
            SURFACE,
            "level = \"required\"",
            "level = \"required\"\nrisk_class = \"high\"",
        )?;
        Ok(())
    })?;
    let (_reduced_root, reduced) = fixture(|root| {
        risk_neutral_policy(root)?;
        replace(
            root,
            "eqm/contracts/auth.signup.toml",
            "risk_class = \"high\"",
            "risk_class = \"medium\"",
        )?;
        replace(
            root,
            "eqm/runners/runner.android.toml",
            "timeout_ms = 60000",
            "timeout_ms = 61000",
        )?;
        Ok(())
    })?;
    let selection = selection(1, "us")?;
    let prepare = |session: &PreparedSession| {
        prepare_obligations_from_request(
            session.finalized(),
            EvaluationMode::Release,
            &selection,
            None,
        )
        .map(|prepared| prepared.universe().clone())
    };
    let base = prepare(&base)?;
    let equal = prepare(&equal)?;
    let reduced = prepare(&reduced)?;
    assert_eq!(base.coordinates(), reduced.coordinates());
    assert!(compare_protected_scope(&equal, &base)?.is_empty());
    let issues = compare_protected_scope(&base, &reduced)?;
    assert!(issues.iter().any(|issue| matches!(issue,
        ProtectedScopeIssue::RequirementWeakened(id) if id.local() == "email_default"
    )));
    assert!(issues.iter().any(|issue| matches!(issue,
        ProtectedScopeIssue::RunnerChanged(id) if id.as_str() == "runner.android"
    )));
    assert!(!issues.iter().any(|issue| matches!(
        issue,
        ProtectedScopeIssue::ObligationRemoved(_) | ProtectedScopeIssue::EvidenceMappingChanged(_)
    )));
    Ok(())
}
