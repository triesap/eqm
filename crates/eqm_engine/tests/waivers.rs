//! Exact protected waiver evaluation fixtures.

mod support;

use eqm_domain::{
    DimensionId, Extensions, Facet, Policy, PolicyId, PositiveDays, ProfileId, Revision,
    SymbolicValueId, Waiver, WaiverBuildError, WaiverPolicy, WaiverProfileScope, WaiverScope,
};
use eqm_engine::{
    ApplicabilityContext, AuthorityOrigin, EvaluationMode, FinalizedWorkspaceGraph,
    FragmentDigestMap, PolicyProfileRequest, PolicyRef, ProfileRequest, RequiredUniverse,
    WaivableStatus, WaiverEvaluation, WaiverInvalidReason, derive_required_universe,
    evaluate_waivers, expand_fragments, resolve_graph, select_policy_profiles,
};
use eqm_manifest::canonicalize_fragment;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

fn waiver_fixture(
    profile_revision: u64,
    region: Option<&str>,
) -> Result<(tempfile::TempDir, FinalizedWorkspaceGraph, RequiredUniverse), Box<dyn Error>> {
    let (repository, loaded) = support::loaded_example_with(|root| {
        if profile_revision != 1 {
            let path = root.join("eqm/profiles/audience.default.toml");
            let profile = std::fs::read_to_string(&path)?;
            std::fs::write(
                path,
                profile.replace("revision = 1", &format!("revision = {profile_revision}")),
            )?;
        }
        Ok(())
    })?;
    let graph = resolve_graph(loaded.graph_input().clone(), loaded.source_map())?;
    let selection_graph = graph.clone();
    let digests: FragmentDigestMap = graph
        .fragments()
        .iter()
        .map(|(key, fragment)| Ok((key.clone(), canonicalize_fragment(fragment)?.digest())))
        .collect::<Result<_, Box<dyn Error>>>()?;
    let finalized = expand_fragments(graph, &digests, loaded.source_map())?;
    let selected_region = region.map(SymbolicValueId::new).transpose()?;
    let request = PolicyProfileRequest::new(
        AuthorityOrigin::ProtectedBaseline,
        PolicyRef::new(PolicyId::new("consumer.critical_flow")?, Revision::new(1)?),
        vec![ProfileRequest::new(
            ProfileId::new("audience.default")?,
            Revision::new(profile_revision)?,
            vec![(DimensionId::new("region")?, selected_region.clone())],
        )?],
    )?;
    let selection = select_policy_profiles(
        &selection_graph,
        EvaluationMode::Release,
        Some(&request),
        None,
    )?;
    let profile = selection_graph
        .profiles()
        .values()
        .next()
        .ok_or("profile missing")?;
    let context = ApplicabilityContext::new(
        profile,
        BTreeMap::from([(DimensionId::new("region")?, selected_region)]),
    )?;
    let universe = derive_required_universe(
        &finalized,
        &selection,
        &context,
        Some(eqm_domain::Sha256Digest::hash_content(b"fixture release")),
    )?;
    Ok((repository, finalized, universe))
}

fn with_scope(
    waiver: &Waiver,
    scope: WaiverScope,
    controls: Vec<Facet>,
) -> Result<Waiver, WaiverBuildError> {
    Waiver::new(
        waiver.id().clone(),
        waiver.revision(),
        waiver.owners().iter().cloned().collect(),
        waiver.policy().clone(),
        scope,
        waiver.reason().clone(),
        waiver.issue().clone(),
        waiver.approvers().iter().cloned().collect(),
        waiver.starts_on(),
        waiver.expires_on(),
        controls,
        waiver.extensions().clone(),
    )
}

#[test]
fn unknown_profile_value_does_not_match_an_unrelated_dimension() -> Result<(), Box<dyn Error>> {
    let (_repository, finalized, universe) = waiver_fixture(1, None)?;
    let waiver = finalized
        .graph()
        .waivers()
        .values()
        .next()
        .ok_or("waiver missing")?;
    let scope = waiver.scope();
    let coordinate = universe
        .obligations()
        .keys()
        .find(|key| {
            key.requirement == *scope.requirement()
                && matches!(&key.subject, eqm_engine::ScopeSubject::Target(target)
                if scope.target() == &eqm_domain::EvidenceScopeSubject::Target(target.clone()))
                && scope.facets().contains(&key.facet)
        })
        .ok_or("waiver coordinate with unknown profile")?;
    let profile = coordinate
        .profiles
        .values()
        .next()
        .ok_or("selected profile")?;
    assert_eq!(
        profile.values().get(&DimensionId::new("region")?),
        Some(&None)
    );
    let changed = with_scope(
        waiver,
        WaiverScope::new(
            scope.target().clone(),
            scope.unit().clone(),
            scope.requirement().clone(),
            scope.facets().iter().copied().collect(),
            vec![WaiverProfileScope::new(
                profile.id().clone(),
                vec![(DimensionId::new("other")?, SymbolicValueId::new("us")?)],
            )?],
        )?,
        waiver.controls().iter().copied().collect(),
    )?;
    let rejected = evaluate_waivers(
        &[&changed],
        universe.policy(),
        coordinate,
        WaivableStatus::Missing,
        "2026-08-15".parse()?,
        waiver.approvers(),
        waiver.controls(),
    );
    assert_eq!(
        rejected,
        WaiverEvaluation::NotApplied(BTreeMap::from([(
            waiver.id().clone(),
            BTreeSet::from([WaiverInvalidReason::Profiles])
        ),]))
    );
    Ok(())
}

#[test]
fn exact_valid_waiver_is_visible_but_never_satisfies_evidence() -> Result<(), Box<dyn Error>> {
    let (_repository, finalized, universe) = waiver_fixture(1, Some("us"))?;
    let obligation = universe
        .obligations()
        .keys()
        .find(|key| key.requirement.as_str().ends_with("#email_default"))
        .ok_or("email obligation missing")?;
    let waiver = finalized
        .graph()
        .waivers()
        .values()
        .next()
        .ok_or("waiver missing")?;
    let policy = universe.policy();
    let protected = waiver.approvers().clone();
    let controls = BTreeSet::from([Facet::Behavior]);
    assert_eq!(
        evaluate_waivers(
            &[waiver],
            policy,
            obligation,
            WaivableStatus::Missing,
            "2026-08-15".parse()?,
            &protected,
            &controls,
        ),
        WaiverEvaluation::Waived(waiver.id().clone())
    );
    let satisfied = evaluate_waivers(
        &[waiver],
        policy,
        obligation,
        WaivableStatus::Satisfied,
        "2026-08-15".parse()?,
        &protected,
        &controls,
    );
    assert!(matches!(satisfied, WaiverEvaluation::NotApplied(_)));
    if let WaiverEvaluation::NotApplied(reasons) = satisfied {
        assert!(reasons[waiver.id()].contains(&WaiverInvalidReason::Status));
    }
    let expired = evaluate_waivers(
        &[waiver],
        policy,
        obligation,
        WaivableStatus::Missing,
        "2026-08-31".parse()?,
        &BTreeSet::new(),
        &BTreeSet::new(),
    );
    if let WaiverEvaluation::NotApplied(reasons) = expired {
        assert!(reasons[waiver.id()].contains(&WaiverInvalidReason::Date));
        assert!(reasons[waiver.id()].contains(&WaiverInvalidReason::Approvers));
        assert!(reasons[waiver.id()].contains(&WaiverInvalidReason::UnsatisfiedControls));
    } else {
        return Err("invalid waiver applied".into());
    }
    let stricter = Policy::new(
        policy.id().clone(),
        policy.revision(),
        policy.title().clone(),
        policy.owners().iter().cloned().collect(),
        policy.profiles().iter().cloned().collect(),
        policy.required_targets().iter().cloned().collect(),
        policy.rules().to_vec(),
        WaiverPolicy::new(
            true,
            Some(PositiveDays::new(29)?),
            None,
            vec![Facet::Behavior],
        )?,
        policy.description().cloned(),
        Extensions::default(),
    )?;
    let duration = evaluate_waivers(
        &[waiver],
        &stricter,
        obligation,
        WaivableStatus::Failed,
        "2026-08-15".parse()?,
        &protected,
        &controls,
    );
    if let WaiverEvaluation::NotApplied(reasons) = duration {
        assert!(reasons[waiver.id()].contains(&WaiverInvalidReason::Duration));
    } else {
        return Err("overlong waiver applied".into());
    }
    assert!(matches!(
        evaluate_waivers(
            &[waiver, waiver],
            policy,
            obligation,
            WaivableStatus::Stale,
            "2026-08-15".parse()?,
            &protected,
            &controls,
        ),
        WaiverEvaluation::Ambiguous(_)
    ));
    Ok(())
}

#[test]
fn exact_facet_application_requires_approval_context_and_contributing_status()
-> Result<(), Box<dyn Error>> {
    use eqm_domain::*;
    use eqm_engine::{
        CompletePolicyResolution, CoverageStatus, EvidenceOutcome, FacetEvaluationInput,
        FacetStatus, FreshnessStatus, ScopeSubject, SupportingCheck, TrustEvaluation, TruthValue,
        WaiverApproval, WaiverCandidate, WaiverContext, WaiverControls, WaiverFacetFacts,
        WaiverRequest, evaluate_facet_waivers, evaluate_required_facets,
    };
    let (_repository, finalized, universe) = waiver_fixture(1, Some("us"))?;
    let waiver = finalized
        .graph()
        .waivers()
        .values()
        .next()
        .ok_or("waiver missing")?;
    let coordinate = universe
        .obligations()
        .keys()
        .find(|key| {
            key.requirement == *waiver.scope().requirement()
                && matches!(&key.subject, ScopeSubject::Target(target)
                if waiver.scope().target() == &EvidenceScopeSubject::Target(target.clone()))
                && waiver.scope().facets().contains(&key.facet)
        })
        .ok_or("exact waiver coordinate missing")?;
    let subject = |commit: &str| {
        Ok::<_, Box<dyn Error>>(EvidenceSubject::new(
            "https://example.test/product".parse()?,
            Sha256Digest::hash_content(b"repo"),
            waiver.scope().target().clone(),
            commit.repeat(40).parse()?,
            Some(SelectorText::new("build")?),
            Some(Sha256Digest::hash_content(b"artifact")),
            Sha256Digest::hash_content(b"configuration"),
        ))
    };
    let ScopeSubject::Target(target) = &coordinate.subject else {
        return Err("expected exact target".into());
    };
    let context = WaiverContext {
        coordinate: coordinate.clone(),
        identity: ObligationDigest::hash_content(b"exact fixture context"),
        subject: subject("a")?,
        target: target.clone(),
        subjects: None,
    };
    let approval = WaiverApproval {
        origin: AuthorityOrigin::ProtectedBaseline,
        waiver,
        context: &context,
        approvers: waiver.approvers(),
    };
    let candidate = WaiverCandidate {
        waiver,
        approval: Some(&approval),
    };
    let controls = BTreeSet::from([Facet::Behavior]);
    let request = WaiverRequest {
        universe: &universe,
        context: &context,
        evaluated_on: "2026-08-15".parse()?,
        controls: Some(WaiverControls {
            context: &context,
            satisfied: &controls,
        }),
    };
    let mut input = FacetEvaluationInput {
        applicability: TruthValue::True,
        context_valid: true,
        coverage: CoverageStatus::Missing,
        outcome: EvidenceOutcome::Missing,
        freshness: FreshnessStatus::Fresh,
        trust: TrustEvaluation::Sufficient,
        structure: SupportingCheck::Passed,
        exposure: SupportingCheck::NotRequired,
        release: SupportingCheck::NotRequired,
        waiver: WaiverEvaluation::Waived(waiver.id().clone()),
    };
    let assess = |input: &FacetEvaluationInput,
                  request: &WaiverRequest<'_>,
                  candidates: &[WaiverCandidate<'_>]| {
        evaluate_facet_waivers(
            WaiverFacetFacts {
                context: &context,
                input,
            },
            request,
            candidates,
        )
    };
    let applied = assess(&input, &request, &[candidate]);
    assert_eq!(applied.provisional, FacetStatus::Missing);
    assert_eq!(applied.status, FacetStatus::Waived);
    assert_eq!(applied.contributing.as_ref(), Some(waiver.id()));
    let unapproved = assess(
        &input,
        &request,
        &[WaiverCandidate {
            waiver,
            approval: None,
        }],
    );
    assert_eq!(unapproved.status, FacetStatus::Missing);
    assert!(unapproved.rejected[waiver.id()].contains(&WaiverInvalidReason::Approval));
    let evaluated = evaluate_required_facets(
        &universe,
        BTreeMap::from([(coordinate.clone(), input.clone())]),
    )?;
    let resolution = CompletePolicyResolution::new(universe.clone(), evaluated)?;
    assert_eq!(resolution.facets()[coordinate], FacetStatus::Missing);

    let foreign_facts = WaiverContext {
        subject: subject("b")?,
        ..context.clone()
    };
    let unrelated_facts = evaluate_facet_waivers(
        WaiverFacetFacts {
            context: &foreign_facts,
            input: &input,
        },
        &request,
        &[candidate],
    );
    assert_eq!(unrelated_facts.status, FacetStatus::Unknown);
    assert!(unrelated_facts.rejected[waiver.id()].contains(&WaiverInvalidReason::Context));

    for (outcome, status) in [
        (EvidenceOutcome::Unknown, FacetStatus::Unknown),
        (EvidenceOutcome::Unstable, FacetStatus::Unstable),
    ] {
        input.outcome = outcome;
        let rejected = assess(&input, &request, &[candidate]);
        assert_eq!(rejected.status, status);
        assert!(rejected.contributing.is_none());
        assert!(rejected.rejected[waiver.id()].contains(&WaiverInvalidReason::Status));
    }
    input.outcome = EvidenceOutcome::Missing;
    let (_revised_repository, _, revised) = waiver_fixture(2, Some("us"))?;
    let revised_key = revised
        .obligations()
        .keys()
        .find(|key| {
            key.requirement == coordinate.requirement
                && key.subject == coordinate.subject
                && key.facet == coordinate.facet
        })
        .ok_or("revised profile coordinate missing")?;
    let mut wrong_policy_revision = context.clone();
    wrong_policy_revision.coordinate.policy_revision = Revision::new(2)?;
    let mut wrong_release = context.clone();
    wrong_release.coordinate.release_context = None;
    for other in [
        wrong_policy_revision,
        wrong_release,
        WaiverContext {
            coordinate: revised_key.clone(),
            ..context.clone()
        },
        WaiverContext {
            subject: subject("b")?,
            ..context.clone()
        },
        WaiverContext {
            identity: ObligationDigest::hash_content(b"other context"),
            ..context.clone()
        },
    ] {
        let foreign = WaiverApproval {
            context: &other,
            ..approval
        };
        let rejected = assess(
            &input,
            &request,
            &[WaiverCandidate {
                waiver,
                approval: Some(&foreign),
            }],
        );
        assert_eq!(rejected.status, FacetStatus::Missing);
        assert!(rejected.rejected[waiver.id()].contains(&WaiverInvalidReason::Approval));
    }
    let deadline = WaiverRequest {
        evaluated_on: waiver.expires_on(),
        ..request
    };
    let expired = assess(&input, &deadline, &[candidate]);
    assert!(expired.rejected[waiver.id()].contains(&WaiverInvalidReason::Date));
    let no_controls = WaiverRequest {
        controls: None,
        ..request
    };
    let absent_controls = assess(&input, &no_controls, &[candidate]);
    assert!(
        absent_controls.rejected[waiver.id()].contains(&WaiverInvalidReason::UnsatisfiedControls)
    );
    let mut foreign_inapplicable = input.clone();
    foreign_inapplicable.applicability = TruthValue::False;
    assert_eq!(
        evaluate_facet_waivers(
            WaiverFacetFacts {
                context: &foreign_facts,
                input: &foreign_inapplicable
            },
            &request,
            &[],
        )
        .status,
        FacetStatus::Unknown,
    );
    let scope = waiver.scope();
    let EvidenceScopeSubject::Target(target) = scope.target() else {
        return Err("fixture waiver should target one implementation".into());
    };
    for (target, facets, controls, reason) in [
        (
            EvidenceScopeSubject::target_set(vec![target.clone(), TargetId::new("other")?])?,
            scope.facets().iter().copied().collect(),
            waiver.controls().iter().copied().collect(),
            WaiverInvalidReason::Subject,
        ),
        (
            scope.target().clone(),
            vec![Facet::Visual],
            waiver.controls().iter().copied().collect(),
            WaiverInvalidReason::Facet,
        ),
        (
            scope.target().clone(),
            scope.facets().iter().copied().collect(),
            vec![Facet::Behavior, Facet::Visual],
            WaiverInvalidReason::UnsatisfiedControls,
        ),
    ] {
        let changed = with_scope(
            waiver,
            WaiverScope::new(
                target,
                scope.unit().clone(),
                scope.requirement().clone(),
                facets,
                scope.profiles().values().cloned().collect(),
            )?,
            controls,
        )?;
        let foreign = WaiverApproval {
            waiver: &changed,
            ..approval
        };
        let rejected = assess(
            &input,
            &request,
            &[WaiverCandidate {
                waiver: &changed,
                approval: Some(&foreign),
            }],
        );
        assert_eq!(rejected.status, FacetStatus::Missing);
        assert!(rejected.rejected[waiver.id()].contains(&reason));
        let substituted = assess(
            &input,
            &request,
            &[WaiverCandidate {
                waiver: &changed,
                approval: Some(&approval),
            }],
        );
        assert!(substituted.rejected[waiver.id()].contains(&WaiverInvalidReason::Approval));
        let conflicting = assess(
            &input,
            &request,
            &[
                candidate,
                WaiverCandidate {
                    waiver: &changed,
                    approval: Some(&foreign),
                },
            ],
        );
        assert_eq!(conflicting.status, FacetStatus::Missing);
        assert!(
            conflicting.rejected[waiver.id()].contains(&WaiverInvalidReason::DuplicateIdentity)
        );
        assert!(conflicting.contributing.is_none());
    }
    let competing = assess(&input, &request, &[candidate, candidate]);
    assert_eq!(competing.status, FacetStatus::Missing);
    assert!(competing.contributing.is_none());
    assert_eq!(competing.ambiguous, BTreeSet::from([waiver.id().clone()]));
    Ok(())
}

#[test]
fn calendar_day_duration_is_exact_and_ordered() -> Result<(), Box<dyn Error>> {
    let start = "2026-08-01".parse::<eqm_domain::CalendarDate>()?;
    let expiry = "2026-08-31".parse::<eqm_domain::CalendarDate>()?;
    assert_eq!(start.days_until(expiry), Some(30));
    assert_eq!(expiry.days_until(start), None);
    Ok(())
}
