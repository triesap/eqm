//! Release controls with verified direct evidence and missing grouped evidence.

use super::{
    Error, FacetStatus, Path, ReleaseTrustAuthority, RepoPath, ScopeSubject, SessionRequest,
    TargetId, checked_release_authority, evaluation, execute_with_authority, option, prepare,
    prepare_release_candidate, release_fixture_with, release_invocation, single_member_target_set,
    wrong_provider_scope,
};

#[test]
fn verified_target_facets_cannot_replace_provider_and_scenario_decisions()
-> Result<(), Box<dyn Error>> {
    type Transform = fn(&Path) -> Result<(), Box<dyn Error>>;
    let cases: [(Transform, bool); 2] = [
        (wrong_provider_scope, true),
        (single_member_target_set, false),
    ];
    for (transform, provider) in cases {
        let repository = release_fixture_with("pass", false, "signed_ci", transform)?;
        let root = repository.path();
        let now = "2026-08-08T12:00:00Z".parse()?;
        let authority = checked_release_authority(root, now)?;
        let invocation = release_invocation("pass")?;
        let record_path = RepoPath::new(
            option(&invocation, "--release-record").ok_or("fixture release record")?,
        )?;
        let selection = evaluation::release_selection_request(
            invocation.global.policy.as_deref(),
            &invocation.global.profiles,
            &invocation.global.scenarios,
        )?;
        let session = prepare(
            &SessionRequest::at(invocation.global.clone(), invocation.command.name, now),
            root,
        )?;
        let candidate = prepare_release_candidate(&session, &record_path)?;
        let prepared = candidate.prepare_authority(&selection, authority.graph_provider())?;
        let selected =
            eqm_application::prepare_expected_selections(session.finalized(), &prepared, None)?;
        let identities =
            eqm_application::prepare_obligation_identities(session.finalized(), &selected)?;
        let snapshot = authority
            .evaluate_snapshot(&candidate, &prepared, &identities)?
            .ok_or("protected fixture snapshot")?;
        let conformance = snapshot.conformance();
        let target = TargetId::new("web")?;
        let assessment = conformance
            .target(&target)
            .ok_or("protected fixture target")?;
        let facets = conformance.resolution().facets();
        let mut direct = assessment.required().iter().filter(|key| {
            matches!(&key.subject, ScopeSubject::Target(candidate) if candidate == &target)
        }).peekable();
        assert!(direct.peek().is_some());
        for key in direct {
            let decision = conformance.resolution().decisions().get(key);
            assert_eq!(
                facets.get(key),
                Some(&FacetStatus::Satisfied),
                "{key:?}: reasons {:?}, checks {:?}",
                decision.map(eqm_engine::FacetDecision::reasons),
                decision.map(|decision| decision
                    .verification()
                    .iter()
                    .map(|check| { (&check.binding().object, check.status(), check.reasons()) })
                    .collect::<Vec<_>>()),
            );
        }
        assert!(assessment.missing().iter().any(|key| match &key.subject {
            ScopeSubject::CheckedProvider(_) => provider,
            ScopeSubject::Scenario(_) => !provider,
            _ => false,
        }));
        let outcome = execute_with_authority(invocation, root, now, &authority)?;
        assert_eq!(outcome.exit_code, 7);
        assert_eq!(outcome.payload.json["result"]["status"], "unknown");
    }
    Ok(())
}
