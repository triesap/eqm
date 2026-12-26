//! S044: application-owned selection orchestration with explicit mode/authority.
//!
//! These tests drive the real example workspace through `prepare` and the new
//! application operation, proving that the development baseline is explicit and
//! that protected modes can never take an implicit development branch or a
//! candidate-local authority.

#[path = "support/configured_baseline.rs"]
mod configured_baseline;

use eqm_application::{
    AuthorityError, AuthorityProvider, AuthorityRequest, ObligationPreparationError,
    PolicyReference, PolicySelectionRequest, ProfileSelection, ProtectedPreparationError,
    SelectionPreparationError, SessionRequest, prepare, prepare_obligations,
    prepare_protected_obligations, resolve_selection_request,
};
use eqm_domain::{DimensionId, PolicyId, ProfileId, Revision, SymbolicValueId, UtcInstant};
use eqm_engine::{
    AuthorityOrigin, EvaluationMode, PolicyProfileRequest, PolicyRef, ProfileRequest,
    SelectionError,
};
use std::cell::{Cell, RefCell, RefMut};
use std::error::Error;
use std::fs;
use std::path::Path;

struct ProtectedGraph {
    graph: eqm_engine::FinalizedWorkspaceGraph,
    calls: Cell<usize>,
    scope_bindings: eqm_domain::RequirementScenarioBindings,
    selection: PolicySelectionRequest,
}

impl AuthorityProvider for ProtectedGraph {
    fn load_authority(
        &self,
        request: &AuthorityRequest,
    ) -> Result<eqm_application::ProtectedAuthority<'_>, AuthorityError> {
        assert_eq!(request.mode, EvaluationMode::Release);
        self.calls.set(self.calls.get() + 1);
        let material = eqm_application::authority::BaselineMaterial {
            graph: &self.graph,
            scope_bindings: &self.scope_bindings,
            selection: self.selection.clone(),
            expected_selections: Default::default(),
        };
        let configuration = configured_baseline::configuration(*request, &material)?;
        Ok(
            eqm_application::ProtectedAuthority::new(configuration, material)
                .with_evaluator_observation(configured_baseline::observation(*request)?),
        )
    }
}

fn exact_selection() -> Result<PolicySelectionRequest, Box<dyn Error>> {
    Ok(typed(
        Some(PolicyReference::new(
            PolicyId::new("consumer.critical_flow")?,
            Some(Revision::new(1)?),
        )),
        vec![ProfileSelection::new(
            ProfileId::new("audience.default")?,
            Some(Revision::new(1)?),
            vec![(
                DimensionId::new("region")?,
                Some(SymbolicValueId::new("us")?),
            )],
        )],
    ))
}

struct MeasuredProvider<'a> {
    configuration: eqm_application::authority::ProtectedAuthorityConfiguration,
    material: eqm_application::authority::BaselineMaterial<'a>,
    observation: Option<eqm_application::authority::EvaluatorObservation>,
    verifier: Option<&'a dyn eqm_application::EvidenceVerifier>,
}

impl AuthorityProvider for MeasuredProvider<'_> {
    fn load_authority(
        &self,
        _: &AuthorityRequest,
    ) -> Result<eqm_application::ProtectedAuthority<'_>, AuthorityError> {
        let authority = eqm_application::ProtectedAuthority::new(
            self.configuration.clone(),
            self.material.clone(),
        );
        let authority = match self.verifier {
            Some(verifier) => authority.with_verifier(verifier),
            None => authority,
        };
        Ok(match &self.observation {
            Some(observation) => authority.with_evaluator_observation(observation.clone()),
            None => authority,
        })
    }
}

#[test]
fn protected_waiver_approval_binds_the_current_declaration_and_execution_scope()
-> Result<(), Box<dyn Error>> {
    use eqm_application::authority::{
        ApprovedAuthorityTransition, AuthorityConfigurationError, BaselineMaterial,
        ProtectedAuthorityConfiguration, ProtectedWaiverApproval,
    };
    use eqm_application::{
        PreparedObligationIdentities, PreparedSession, prepare_expected_selections,
        prepare_obligation_identities,
    };
    use eqm_domain::{
        EvidenceScopeSubject, EvidenceSubject, Facet, RequirementScenarioBindings, SelectorText,
        Sha256Digest,
    };
    use eqm_engine::{
        CoverageStatus, EvidenceOutcome, FacetEvaluationInput, FacetStatus, FreshnessStatus,
        ScopeSubject, SupportingCheck, TrustEvaluation, TruthValue, WaiverCandidate, WaiverContext,
        WaiverControls, WaiverEvaluation, WaiverFacetFacts, WaiverRequest, evaluate_facet_waivers,
    };
    use std::collections::{BTreeMap, BTreeSet};

    struct WaiverAuthority<'a> {
        current: MeasuredProvider<'a>,
        successor: Option<ProtectedAuthorityConfiguration>,
    }
    impl AuthorityProvider for WaiverAuthority<'_> {
        fn load_authority(
            &self,
            request: &AuthorityRequest,
        ) -> Result<eqm_application::ProtectedAuthority<'_>, AuthorityError> {
            let current = self.current.load_authority(request)?;
            Ok(match &self.successor {
                Some(successor) => current.with_transition(ApprovedAuthorityTransition::new(
                    Revision::new(2).map_err(|_| AuthorityError::Invalid)?,
                    self.current.configuration.clone(),
                    successor.clone(),
                    self.current.material.clone(),
                )),
                None => current,
            })
        }
    }

    fn prepare_with_operator(
        session: &PreparedSession,
        release: Sha256Digest,
        approvals: Vec<ProtectedWaiverApproval>,
        predecessor_only: bool,
    ) -> Result<PreparedObligationIdentities, Box<dyn Error>> {
        let input = exact_selection()?;
        let request =
            AuthorityRequest::new(EvaluationMode::Release).with_release_context(Some(release));
        let scopes = RequirementScenarioBindings::new(vec![])?;
        let material = BaselineMaterial {
            graph: session.finalized(),
            scope_bindings: &scopes,
            selection: input.clone(),
            expected_selections: BTreeMap::new(),
        };
        let base = configured_baseline::configuration(request, &material)?;
        let configuration = base.clone().with_waiver_approvals(approvals)?;
        let provider = WaiverAuthority {
            current: MeasuredProvider {
                configuration,
                material,
                observation: Some(configured_baseline::observation(request)?),
                verifier: None,
            },
            successor: predecessor_only.then_some(base),
        };
        let prepared = prepare_protected_obligations(
            session.finalized(),
            EvaluationMode::Release,
            &input,
            Some(&provider),
            Some(release),
        )?;
        let frozen = prepare_expected_selections(session.finalized(), &prepared, None)?;
        Ok(prepare_obligation_identities(session.finalized(), &frozen)?)
    }

    let repository = example()?;
    let now = "2026-08-15T12:00:00Z".parse()?;
    let open = || prepare(&SessionRequest::new(None, now), repository.path());
    let session = open()?;
    let release = Sha256Digest::hash_content(b"operator selected release");
    let authored = prepare_with_operator(&session, release, vec![], false)?;
    let waiver = session
        .finalized()
        .graph()
        .waivers()
        .values()
        .next()
        .ok_or("fixture waiver")?;
    let target = eqm_domain::TargetId::new("android")?;
    let context_for = |stage: &PreparedSession,
                       prepared: &PreparedObligationIdentities,
                       commit: &str| {
        let (coordinate, identity) = prepared
            .identities()
            .iter()
            .find(|(key, _)| {
                key.requirement == *waiver.scope().requirement()
                    && key.facet == Facet::Behavior
                    && key.subject == ScopeSubject::Target(target.clone())
            })
            .ok_or("fixture waiver coordinate")?;
        let configuration = eqm_application::prepare_target_configuration(stage, &target)?.digest();
        Ok::<_, Box<dyn Error>>(WaiverContext {
            coordinate: coordinate.clone(),
            identity: identity.digest(),
            subject: EvidenceSubject::new(
                "https://example.com/waiver-fixture".parse()?,
                Sha256Digest::hash_content(b"fixture repository"),
                EvidenceScopeSubject::Target(target.clone()),
                commit.repeat(40).parse()?,
                Some(SelectorText::new("20")?),
                Some(Sha256Digest::hash_content(b"fixture artifact")),
                configuration.as_digest(),
            ),
            target: target.clone(),
            subjects: None,
        })
    };
    let context = context_for(&session, &authored, "a")?;
    assert!(authored.approved_waivers(&context, now).is_empty());
    let approve = |context, time, approvers| {
        ProtectedWaiverApproval::from_operator(
            waiver.clone(),
            context,
            approvers,
            time,
            Sha256Digest::hash_content(b"independent fixture approval original"),
        )
    };
    assert!(matches!(
        approve(context.clone(), now, BTreeSet::new()),
        Err(AuthorityConfigurationError::InvalidWaiverApproval)
    ));
    let issued = "2026-08-02T12:00:00Z".parse()?;
    let approval = approve(context.clone(), issued, waiver.approvers().clone())?;
    let other_subject = context_for(&session, &authored, "b")?;
    let other_approval = approve(other_subject.clone(), issued, waiver.approvers().clone())?;
    let protected = prepare_with_operator(
        &session,
        release,
        vec![approval.clone(), other_approval],
        false,
    )?;
    assert_ne!(protected.evaluator_receipt(), authored.evaluator_receipt());
    let eligible = protected.approved_waivers(&context, now);
    assert_eq!(eligible.len(), 1);
    assert_eq!(eligible[0].context, &context);
    assert_eq!(eligible[0].waiver, waiver);
    let candidate = [WaiverCandidate {
        waiver,
        approval: eligible.first(),
    }];
    let mut facet = FacetEvaluationInput {
        applicability: TruthValue::True,
        context_valid: true,
        coverage: CoverageStatus::Missing,
        outcome: EvidenceOutcome::Missing,
        freshness: FreshnessStatus::Fresh,
        trust: TrustEvaluation::Sufficient,
        structure: SupportingCheck::Passed,
        exposure: SupportingCheck::NotRequired,
        release: SupportingCheck::NotRequired,
        waiver: WaiverEvaluation::NotApplied(BTreeMap::new()),
    };
    let satisfied_controls = BTreeSet::from([Facet::Behavior]);
    let mut request = WaiverRequest {
        universe: protected.universe(),
        context: &context,
        evaluated_on: now.calendar_date(),
        controls: Some(WaiverControls {
            context: &context,
            satisfied: &satisfied_controls,
        }),
    };
    let assess = |input: &FacetEvaluationInput, request: &WaiverRequest<'_>| {
        evaluate_facet_waivers(
            WaiverFacetFacts {
                context: &context,
                input,
            },
            request,
            &candidate,
        )
    };
    let waived = assess(&facet, &request);
    assert_eq!(waived.status, FacetStatus::Waived);
    assert_eq!(waived.contributing.as_ref(), Some(waiver.id()));
    request.controls = None;
    assert_eq!(assess(&facet, &request).status, FacetStatus::Missing);
    request.controls = Some(WaiverControls {
        context: &context,
        satisfied: &satisfied_controls,
    });
    for outcome in [EvidenceOutcome::Unknown, EvidenceOutcome::Unstable] {
        facet.outcome = outcome;
        assert!(assess(&facet, &request).contributing.is_none());
    }
    for time in ["2026-08-02T11:59:59Z", "2026-08-31T00:00:00Z"] {
        assert!(
            protected
                .approved_waivers(&context, time.parse()?)
                .is_empty()
        );
    }
    let mut wrong_policy = context.clone();
    wrong_policy.coordinate.policy_revision = Revision::new(2)?;
    let mut wrong_profile = context.clone();
    let revised = example()?;
    let revised_path = revised.path().join("eqm/profiles/audience.default.toml");
    let revised_text = fs::read_to_string(&revised_path)?.replace("revision = 1", "revision = 2");
    fs::write(revised_path, revised_text)?;
    let revised_session = prepare(&SessionRequest::new(None, now), revised.path())?;
    let profile = ProfileId::new("audience.default")?;
    let revised_input = typed(
        Some(PolicyReference::new(
            PolicyId::new("consumer.critical_flow")?,
            Some(Revision::new(1)?),
        )),
        vec![ProfileSelection::new(
            profile.clone(),
            Some(Revision::new(2)?),
            vec![(
                DimensionId::new("region")?,
                Some(SymbolicValueId::new("us")?),
            )],
        )],
    );
    let revised_selection = eqm_application::prepare_obligations_from_request(
        revised_session.finalized(),
        EvaluationMode::Development,
        &revised_input,
        Some(release),
    )?;
    wrong_profile.coordinate.profiles = revised_selection.selection().profiles().clone();
    assert_eq!(
        wrong_profile.coordinate.profiles[&profile].values(),
        context.coordinate.profiles[&profile].values()
    );
    assert_eq!(
        wrong_profile.coordinate.profiles[&profile].revision(),
        Revision::new(2)?
    );
    let mut wrong_release = context.clone();
    wrong_release.coordinate.release_context = Some(Sha256Digest::hash_content(b"another release"));
    let only_one = prepare_with_operator(&session, release, vec![approval.clone()], false)?;
    for different in [other_subject, wrong_policy, wrong_profile, wrong_release] {
        assert!(only_one.approved_waivers(&different, now).is_empty());
    }
    assert!(
        prepare_with_operator(
            &session,
            release,
            vec![approval.clone(), approval.clone()],
            false
        )
        .is_err()
    );
    let transitioned = prepare_with_operator(&session, release, vec![approval.clone()], true)?;
    assert!(transitioned.approved_waivers(&context, now).is_empty());
    assert_ne!(
        transitioned.evaluator_receipt(),
        only_one.evaluator_receipt()
    );

    let path = repository
        .path()
        .join("eqm/waivers/android.signup_email.toml");
    let original = fs::read_to_string(&path)?;
    for changed in [
        original.replace(
            "facets = [\"behavior\"]",
            "facets = [\"behavior\", \"accessibility\"]",
        ),
        original
            .replace("2026-08-01", "2026-08-02")
            .replace("2026-08-31", "2026-09-01"),
    ] {
        assert_ne!(changed, original);
        fs::write(&path, changed)?;
        let modified = open()?;
        let pinned = prepare_with_operator(&modified, release, vec![approval.clone()], false)?;
        let modified_context = context_for(&modified, &pinned, "a")?;
        assert!(pinned.approved_waivers(&context, now).is_empty());
        assert!(pinned.approved_waivers(&modified_context, now).is_empty());
    }
    Ok(())
}

#[test]
fn identical_candidate_cannot_replace_the_measured_evaluator_or_reuse_its_receipt()
-> Result<(), Box<dyn Error>> {
    use eqm_application::authority::{BaselineMaterial, EvaluatorObservation};
    use eqm_domain::{RequirementScenarioBindings, SelectorText, Sha256Digest};

    let repository = example()?;
    let time = evaluation_time()?;
    let session = prepare(&SessionRequest::new(None, time), repository.path())?;
    let graph = session.finalized();
    let input = exact_selection()?;
    let scopes = RequirementScenarioBindings::new(vec![])?;
    let material = BaselineMaterial {
        graph,
        scope_bindings: &scopes,
        selection: input.clone(),
        expected_selections: Default::default(),
    };
    let release = Sha256Digest::hash_content(b"first test release");
    let request =
        AuthorityRequest::new(EvaluationMode::Release).with_release_context(Some(release));
    let measured = configured_baseline::evaluator_identity()?;
    let mut other_artifact = measured.clone();
    other_artifact.program.artifact = Sha256Digest::hash_content(b"other evaluator artifact");
    let mut other_version = measured.clone();
    other_version.version = SelectorText::new("0.0.1-test")?;
    let mut other_configuration = measured.clone();
    other_configuration.configuration = Sha256Digest::hash_content(b"other evaluator settings");
    let foreign_release = Sha256Digest::hash_content(b"other test release");
    let foreign_request = request.with_release_context(Some(foreign_release));
    let mut provider = MeasuredProvider {
        configuration: configured_baseline::configuration(request, &material)?,
        material,
        observation: None,
        verifier: None,
    };
    for (observation, expected) in [
        (None, AuthorityError::EvaluatorUnavailable),
        (
            Some(EvaluatorObservation::from_operator(request, other_artifact)),
            AuthorityError::EvaluatorMismatch,
        ),
        (
            Some(EvaluatorObservation::from_operator(request, other_version)),
            AuthorityError::EvaluatorMismatch,
        ),
        (
            Some(EvaluatorObservation::from_operator(
                request,
                other_configuration,
            )),
            AuthorityError::EvaluatorMismatch,
        ),
        (
            Some(EvaluatorObservation::from_operator(
                foreign_request,
                measured.clone(),
            )),
            AuthorityError::EvaluatorMismatch,
        ),
    ] {
        provider.observation = observation;
        assert!(matches!(
            prepare_protected_obligations(graph, request.mode, &input, Some(&provider), Some(release)),
            Err(ProtectedPreparationError::Authority(error)) if error == expected
        ));
    }

    provider.observation = Some(EvaluatorObservation::from_operator(
        request,
        measured.clone(),
    ));
    let preparation =
        prepare_protected_obligations(graph, request.mode, &input, Some(&provider), Some(release))?;
    let receipt = preparation
        .evaluator_receipt()
        .ok_or("missing evaluator receipt")?;
    assert_eq!(receipt.identity(), &measured);
    assert_eq!(receipt.request(), request);
    assert_eq!(
        receipt.authority(),
        provider.configuration.baseline().authority
    );
    assert_eq!(
        receipt.digest(),
        Sha256Digest::hash_content(receipt.bytes())
    );
    let other_provider = MeasuredProvider {
        observation: Some(EvaluatorObservation::from_operator(
            foreign_request,
            measured,
        )),
        configuration: provider.configuration.clone(),
        material: provider.material.clone(),
        verifier: None,
    };
    let changed = prepare_protected_obligations(
        graph,
        request.mode,
        &input,
        Some(&other_provider),
        Some(foreign_release),
    )?;
    check_receipt_contexts(graph, &preparation, &changed, time)
}

#[test]
fn affected_projection_rejects_equal_keys_from_a_different_checked_context()
-> Result<(), Box<dyn Error>> {
    use eqm_application::authority::{BaselineMaterial, EvaluatorObservation};
    use eqm_application::query::project_affected;
    use eqm_application::{prepare_expected_selections, prepare_obligation_identities};
    use eqm_domain::{RequirementScenarioBindings, Sha256Digest, TrustConfigurationDigest};
    use std::collections::BTreeSet;

    let repository = example()?;
    let session = prepare(
        &SessionRequest::new(None, evaluation_time()?),
        repository.path(),
    )?;
    let graph = session.finalized();
    let input = exact_selection()?;
    let scopes = RequirementScenarioBindings::new(vec![])?;
    let material = BaselineMaterial {
        graph,
        scope_bindings: &scopes,
        selection: input.clone(),
        expected_selections: Default::default(),
    };
    let release = Sha256Digest::hash_content(b"affected test release");
    let request =
        AuthorityRequest::new(EvaluationMode::Release).with_release_context(Some(release));
    let measured = configured_baseline::evaluator_identity()?;
    let provider = |trust| -> Result<MeasuredProvider<'_>, AuthorityError> {
        Ok(MeasuredProvider {
            configuration: configured_baseline::configuration_with_pins(
                request,
                &material,
                measured.clone(),
                TrustConfigurationDigest::hash_content(trust),
            )?,
            material: material.clone(),
            observation: Some(EvaluatorObservation::from_operator(
                request,
                measured.clone(),
            )),
            verifier: None,
        })
    };
    let first = provider(b"fixture trust A")?;
    let second = provider(b"fixture trust B")?;
    let scope =
        prepare_protected_obligations(graph, request.mode, &input, Some(&first), Some(release))?;
    let foreign =
        prepare_protected_obligations(graph, request.mode, &input, Some(&second), Some(release))?;
    let identities =
        prepare_obligation_identities(graph, &prepare_expected_selections(graph, &scope, None)?)?;
    let foreign_identities =
        prepare_obligation_identities(graph, &prepare_expected_selections(graph, &foreign, None)?)?;
    assert!(!identities.identities().is_empty());
    assert!(
        identities
            .identities()
            .keys()
            .eq(foreign_identities.identities().keys())
    );
    assert_ne!(
        identities.evaluator_receipt(),
        foreign_identities.evaluator_receipt()
    );
    let Err(error) = project_affected(
        &session,
        &session,
        &scope,
        &foreign_identities,
        BTreeSet::new(),
    ) else {
        return Err("foreign protected context selected affected obligations".into());
    };
    assert_eq!(
        error.to_string(),
        "affected obligation identities do not bind the prepared scope"
    );

    let valid = project_affected(&session, &session, &scope, &identities, BTreeSet::new())?;
    assert_eq!(valid.obligations.len(), identities.identities().len());
    Ok(())
}

fn check_receipt_contexts(
    graph: &eqm_engine::FinalizedWorkspaceGraph,
    first: &eqm_application::PreparedObligations<'_>,
    second: &eqm_application::PreparedObligations<'_>,
    time: UtcInstant,
) -> Result<(), Box<dyn Error>> {
    use eqm_application::trust::{
        VerificationBindingDigestError, protected_verification_binding_digest,
    };
    use eqm_application::{prepare_expected_selections, prepare_obligation_identities};
    use eqm_domain::{
        EvidenceScopeSubject, EvidenceSubject, SemanticEvidenceDigest, Sha256Digest, TargetId,
    };
    use eqm_engine::{ScopeSubject, VerificationBinding, VerificationObject};

    let receipt = first
        .evaluator_receipt()
        .ok_or("missing evaluator receipt")?;
    let other_receipt = second
        .evaluator_receipt()
        .ok_or("missing evaluator receipt")?;
    assert_ne!(receipt.digest(), other_receipt.digest());
    let first_ids =
        prepare_obligation_identities(graph, &prepare_expected_selections(graph, first, None)?)?;
    let second_ids =
        prepare_obligation_identities(graph, &prepare_expected_selections(graph, second, None)?)?;
    let android = TargetId::new("android")?;
    let (key, identity) = first_ids
        .identities()
        .iter()
        .find(|(key, _)| key.subject == ScopeSubject::Target(android.clone()))
        .ok_or("test target obligation")?;
    let mut other_key = key.clone();
    other_key.release_context = other_receipt.request().release_context();
    other_key.release_record_digest = other_key.release_context;
    let other_identity = second_ids
        .identities()
        .get(&other_key)
        .ok_or("second release obligation")?;
    let evidence =
        VerificationObject::Evidence(SemanticEvidenceDigest::hash_content(b"test evidence"));
    let binding = VerificationBinding {
        object: evidence,
        obligation: identity.digest(),
        subject: EvidenceSubject::new(
            "https://example.com/protected-fixture".parse()?,
            Sha256Digest::hash_content(b"test repository"),
            EvidenceScopeSubject::Target(android),
            "a".repeat(40).parse()?,
            None,
            None,
            Sha256Digest::hash_content(b"test target configuration"),
        ),
        grouped_subjects: None,
        trust_configuration: receipt.trust_configuration(),
        evaluated_at: time,
    };
    let first_binding = protected_verification_binding_digest(&binding, first, &first_ids, key)?;
    assert_eq!(
        protected_verification_binding_digest(&binding, second, &second_ids, &other_key),
        Err(VerificationBindingDigestError::EvaluatorContext)
    );
    assert_eq!(
        protected_verification_binding_digest(&binding, second, &first_ids, key),
        Err(VerificationBindingDigestError::EvaluatorContext)
    );
    let other_binding = VerificationBinding {
        obligation: other_identity.digest(),
        ..binding
    };
    assert_ne!(
        first_binding,
        protected_verification_binding_digest(&other_binding, second, &second_ids, &other_key)?
    );
    Ok(())
}

struct VerificationFixtureAdapter {
    sigstore: eqm_application::trust::SigstoreEvidenceVerifier,
    result: RefCell<Option<eqm_application::AdapterVerification>>,
}

impl VerificationFixtureAdapter {
    fn new(program: eqm_application::authority::AuthorityProgram) -> Self {
        Self {
            sigstore: eqm_application::trust::SigstoreEvidenceVerifier::new(program),
            result: RefCell::new(None),
        }
    }

    fn fixture_result(
        &self,
    ) -> Result<RefMut<'_, eqm_application::AdapterVerification>, eqm_application::VerificationError>
    {
        RefMut::filter_map(self.result.borrow_mut(), Option::as_mut)
            .map_err(|_| eqm_application::VerificationError::Unavailable)
    }
}

impl eqm_application::EvidenceVerifier for VerificationFixtureAdapter {
    fn program(&self) -> &eqm_application::authority::AuthorityProgram {
        self.sigstore.program()
    }

    fn verify(
        &self,
        request: &eqm_application::VerificationRequest<'_>,
    ) -> Result<eqm_application::AdapterVerification, eqm_application::VerificationError> {
        match self.result.borrow().as_ref() {
            Some(result) => Ok(result.clone()),
            None => self.sigstore.verify(request),
        }
    }
}

#[test]
fn protected_adapter_requires_explicit_dimensions_and_exact_originals() -> Result<(), Box<dyn Error>>
{
    use eqm_application::authority::{AuthorityProgram, BaselineMaterial};
    use eqm_application::{
        AdapterVerification, VerificationCoordinates, VerificationError, VerificationMaterial,
        VerificationMaterialRole, VerificationOriginals, VerificationPolicy, VerificationRequest,
        prepare_expected_selections, prepare_obligation_identities, verify_protected_input,
    };
    use eqm_domain::{
        BindingId, DurationMillis, EvidenceKind, EvidenceScopeSubject, EvidenceSpecId,
        EvidenceSubject, ExpectedSelectionManifest, ExpectedSelectionManifestDigest,
        ExpectedSelectionSource, Facet, LogicalCaseId, RequirementScenarioBindings,
        SelectionCountUnit, SelectorText, Sha256Digest, TargetId, TrustLevel,
    };
    use eqm_engine::{
        ScopeSubject, VerificationBinding, VerificationCheck, VerificationDimension,
        VerificationObject, VerificationReason, VerificationStatus,
    };
    use std::collections::{BTreeMap, BTreeSet};

    use eqm_application::trust::{
        MaterialValidity, SignerAuthorization, SignerIdentityKind, SignerPurpose,
        VerificationEligibility, verification_subject_digest, verify_historical_input,
    };
    use sigstore_verify::trust_root::SIGSTORE_STAGING_TRUSTED_ROOT;

    let message = include_bytes!("fixtures/sigstore/staging-rekor-v2.txt");
    let bundle = include_bytes!("fixtures/sigstore/staging-rekor-v2.txt.sigstore.json");
    let root = SIGSTORE_STAGING_TRUSTED_ROOT.as_bytes();
    let raw_digest = Sha256Digest::hash_content(message);
    let root_digest: Sha256Digest =
        "sha256:44deb991d4bbf2150751ccee235d9810bce4434383c26d8898c1bcadbace6ed8".parse()?;
    let grant = SignerAuthorization {
        signer: SelectorText::new("jku@goto.fi")?,
        identity_kind: SignerIdentityKind::Email,
        issuer: SelectorText::new("https://github.com/login/oauth")?,
        repository: "https://example.com/protected-fixture".parse()?,
        repository_id: Sha256Digest::hash_content(b"test repository"),
        scope: EvidenceScopeSubject::Target(TargetId::new("android")?),
        grouped_manifest: None,
        purpose: SignerPurpose::Release,
    };
    let revocation = serde_json::to_vec(&serde_json::json!({
        "trustRoot": root_digest.to_string(),
        "signer": grant.credential_digest().to_string(),
        "revoked": false,
    }))?;
    let revocation_digest = Sha256Digest::hash_content(&revocation);
    let validity = MaterialValidity {
        valid_from: "2025-01-01T00:00:00Z".parse()?,
        expires_at: "2027-01-01T00:00:00Z".parse()?,
    };
    let parameters = BTreeMap::from([(
        SelectorText::new("runner_environment")?,
        SelectorText::new("fixture-hosted")?,
    )]);
    fn material_originals<'a>(
        bundle_bytes: &'a [u8],
        root: &'a [u8],
        root_digest: Sha256Digest,
        revocation: &'a [u8],
    ) -> BTreeMap<Sha256Digest, VerificationMaterial<'a>> {
        BTreeMap::from([
            (
                Sha256Digest::hash_content(bundle_bytes),
                VerificationMaterial {
                    role: VerificationMaterialRole::Bundle,
                    bytes: bundle_bytes,
                },
            ),
            (
                root_digest,
                VerificationMaterial {
                    role: VerificationMaterialRole::TrustRoots,
                    bytes: root,
                },
            ),
            (
                Sha256Digest::hash_content(revocation),
                VerificationMaterial {
                    role: VerificationMaterialRole::Revocation,
                    bytes: revocation,
                },
            ),
        ])
    }
    let repository = example()?;
    let time = evaluation_time()?;
    let session = prepare(&SessionRequest::new(None, time), repository.path())?;
    let graph = session.finalized();
    let input = exact_selection()?;
    let scope = RequirementScenarioBindings::new(vec![])?;
    let target = TargetId::new("android")?;
    let configuration = eqm_manifest::canonicalize_target_configuration_v2(
        graph.graph().targets().get(&target).ok_or("test target")?,
    )?
    .digest()
    .as_digest();
    let expected_subject = EvidenceSubject::new(
        grant.repository.clone(),
        grant.repository_id,
        EvidenceScopeSubject::Target(target.clone()),
        "a".repeat(40).parse()?,
        Some(SelectorText::new("1")?),
        Some(Sha256Digest::hash_content(b"fixture release artifact")),
        configuration,
    );
    let policy = VerificationPolicy {
        verifier: "producer://release/test_baseline/test-verifier".parse()?,
        signer: grant.signer.clone(),
        issuer: grant.issuer.clone(),
        signer_authorization: grant.digest()?,
        additional_signer_authorizations: BTreeSet::new(),
        builder: "producer://ci/fixture/builder".parse()?,
        builder_parameters: Some(parameters.clone()),
        subjects: [verification_subject_digest(&expected_subject, None)?]
            .into_iter()
            .collect(),
        eligibility: Some(VerificationEligibility {
            maximum_signature_age: DurationMillis::new(3_600_000)?,
            material_validity: BTreeMap::from([
                (root_digest, validity),
                (revocation_digest, validity),
            ]),
        }),
        producer: "producer://ci/fixture/producer".parse()?,
        required_material: BTreeMap::from([
            (root_digest, VerificationMaterialRole::TrustRoots),
            (revocation_digest, VerificationMaterialRole::Revocation),
        ]),
    };
    let draft = eqm_application::prepare_obligations_from_request(
        graph,
        EvaluationMode::Development,
        &input,
        None,
    )?;
    let baseline_coordinate = draft
        .universe()
        .coordinates()
        .iter()
        .find(|key| {
            key.requirement.as_str() == "account.create.signup.identifier#email_default"
                && key.facet == Facet::Behavior
                && key.subject == ScopeSubject::Target(target.clone())
        })
        .ok_or("fixture behavior obligation")?
        .clone();
    let binding_definition = graph
        .graph()
        .bindings()
        .get(&BindingId::new("binding.android.auth_signup")?)
        .ok_or("fixture binding")?;
    let specification = binding_definition
        .evidence()
        .get(&EvidenceSpecId::new("identifier_behavior")?)
        .ok_or("fixture evidence specification")?;
    let expected = ExpectedSelectionManifest::new(
        ExpectedSelectionSource {
            binding: binding_definition.id().clone(),
            binding_revision: binding_definition.revision(),
            binding_digest: eqm_manifest::canonicalize_binding_v2(binding_definition)?.digest(),
            specification: specification.id().clone(),
            specification_digest: eqm_manifest::canonicalize_evidence_spec_v2(specification)?
                .digest(),
            plan: "plan.fixture".parse()?,
            campaign: "campaign.fixture".parse()?,
        },
        EvidenceKind::Test,
        SelectionCountUnit::LogicalTestCase,
        vec![LogicalCaseId::new("case.fixture")?],
        Vec::new(),
        false,
    )?;
    let selection_digest = eqm_manifest::canonicalize_expected_selection_v2(&expected)?.digest();
    let material = BaselineMaterial {
        graph,
        scope_bindings: &scope,
        selection: input.clone(),
        expected_selections: BTreeMap::from([(baseline_coordinate, vec![expected])]),
    };
    let mut release_record = serde_json::json!({
        "schema": eqm_protocol::RELEASE_RECORD_SCHEMA.to_string(),
        "target": target.as_str(),
        "app_version": "1.0.0",
        "build_number": "1",
        "source_commit": expected_subject.source_commit().as_str(),
        "artifact_digest": expected_subject.artifact_digest().ok_or("fixture artifact")?.to_string(),
        "channel": "production",
        "released_at": time.to_string(),
        "producer": policy.producer.as_str(),
        "claimed_trust": "signed_ci",
    });
    // The fixture object only contains ASCII string keys and values.
    let release_context = Sha256Digest::hash_content(&serde_json::to_vec(&release_record)?);
    release_record["record_digest"] = serde_json::Value::String(release_context.to_string());
    let record_original = serde_json::to_vec(&release_record)?;
    let (_, typed_release) = eqm_protocol::ReleaseRecordDto::decode(&record_original)?;
    let authority_request =
        AuthorityRequest::new(EvaluationMode::Release).with_release_context(Some(release_context));
    let program = AuthorityProgram {
        identity: policy.verifier.clone(),
        artifact: Sha256Digest::hash_content(b"test-verifier"),
    };
    let adapter = VerificationFixtureAdapter::new(program.clone());
    let provider = MeasuredProvider {
        configuration: configured_baseline::configuration_with_pins(
            authority_request,
            &material,
            configured_baseline::evaluator_identity()?,
            policy.digest()?,
        )?,
        material,
        observation: Some(configured_baseline::observation(authority_request)?),
        verifier: Some(&adapter),
    };
    let prepared = prepare_protected_obligations(
        graph,
        authority_request.mode,
        &input,
        Some(&provider),
        Some(release_context),
    )?;
    let frozen = prepare_expected_selections(graph, &prepared, None)?;
    let identities = prepare_obligation_identities(graph, &frozen)?;
    let (coordinate, identity) = identities
        .identities()
        .iter()
        .find(|(coordinate, _)| {
            coordinate.requirement.as_str() == "account.create.signup.identifier#email_default"
                && coordinate.facet == Facet::Behavior
                && coordinate.subject == ScopeSubject::Target(target.clone())
        })
        .ok_or("test obligation")?;
    let binding = VerificationBinding {
        object: VerificationObject::Release(release_context),
        obligation: identity.digest(),
        subject: expected_subject,
        grouped_subjects: None,
        trust_configuration: policy.digest()?,
        evaluated_at: time,
    };
    let coordinates = VerificationCoordinates {
        preparation: &prepared,
        identities: &identities,
        coordinate,
        target: &target,
        binding: &binding,
    };
    let originals = || VerificationOriginals {
        payload: message,
        payload_digest: raw_digest,
        material: material_originals(bundle, root, root_digest, &revocation),
    };
    let request = VerificationRequest::new(originals(), coordinates, &policy)?
        .with_signer_authorization(&grant)?;
    let missing_subject_expectation = VerificationPolicy {
        subjects: Default::default(),
        ..policy.clone()
    };
    assert!(matches!(
        VerificationRequest::new(originals(), coordinates, &missing_subject_expectation),
        Err(VerificationError::MissingSubjectExpectation)
    ));
    let observed = AdapterVerification {
        request: request.identity(),
        checks: VerificationDimension::ALL
            .into_iter()
            .map(|dimension| (dimension, VerificationCheck::Passed))
            .collect(),
        authenticated_signing_times: BTreeSet::from([time]),
        signer: Some(policy.signer.clone()),
        signer_identity_kind: Some(SignerIdentityKind::Email),
        issuer: Some(policy.issuer.clone()),
        signer_authorization: Some(policy.signer_authorization),
        builder: Some(policy.builder.clone()),
        builder_parameters: Some(parameters.clone()),
        producer: Some(policy.producer.clone()),
        subject: Some(binding.subject.clone()),
        grouped_subject: None,
        selection: Some(selection_digest),
        material: Some(
            material_originals(bundle, root, root_digest, &revocation)
                .into_iter()
                .map(|(digest, value)| (digest, value.role))
                .collect(),
        ),
        effective_trust: Some(TrustLevel::SignedCi),
        source_content: None,
    };
    let actual = verify_protected_input(&request, &adapter, time)?;
    assert_eq!(actual.request(), request.identity());
    assert_eq!(actual.assessment().status(), VerificationStatus::Unknown);
    assert!(
        actual
            .assessment()
            .reasons()
            .contains(&VerificationReason::RejectedDimension(
                VerificationDimension::TemporalEligibility
            ))
    );
    for check in [
        VerificationDimension::Signature,
        VerificationDimension::Identity,
        VerificationDimension::Issuer,
        VerificationDimension::SignerAuthority,
        VerificationDimension::Revocation,
        VerificationDimension::Material,
    ] {
        assert!(
            !actual
                .assessment()
                .reasons()
                .contains(&VerificationReason::MissingDimension(check))
                && !actual
                    .assessment()
                    .reasons()
                    .contains(&VerificationReason::RejectedDimension(check))
        );
    }
    assert!(
        actual
            .assessment()
            .reasons()
            .contains(&VerificationReason::MissingDimension(
                VerificationDimension::Subject
            ))
    );
    let archived_at = "2025-06-09T12:00:00Z".parse()?;
    let archived_binding = VerificationBinding {
        evaluated_at: archived_at,
        ..binding.clone()
    };
    let archived_request = || {
        VerificationRequest::new(
            originals(),
            VerificationCoordinates {
                binding: &archived_binding,
                ..coordinates
            },
            &policy,
        )?
        .with_signer_authorization(&grant)
    };
    assert!(matches!(
        verify_protected_input(&archived_request()?, &adapter, time),
        Err(VerificationError::EvaluationTimeMismatch)
    ));
    let eligible_request = archived_request()?;
    let current = verify_protected_input(&eligible_request, &adapter, archived_at)?;
    let repeated = verify_protected_input(&eligible_request, &adapter, archived_at)?;
    assert_eq!(current.request(), repeated.request());
    assert_eq!(
        current.assessment().reasons(),
        repeated.assessment().reasons()
    );
    let archived = verify_historical_input(archived_request()?, &adapter)?;
    let replayed = verify_historical_input(archived_request()?, &adapter)?;
    assert_ne!(archived.request(), archived_request()?.identity());
    assert_eq!(archived.request(), replayed.request());
    assert_eq!(archived.evaluated_at(), archived_at);
    assert_eq!(archived.status(), VerificationStatus::Unknown);
    assert_eq!(archived.status(), replayed.status());
    assert_eq!(archived.reasons(), replayed.reasons());
    assert!(
        !archived
            .reasons()
            .contains(&VerificationReason::MissingDimension(
                VerificationDimension::TemporalEligibility
            ))
            && !archived
                .reasons()
                .contains(&VerificationReason::RejectedDimension(
                    VerificationDimension::TemporalEligibility
                ))
    );

    // Rehearse activation of newly pinned material without changing the archived context.
    let revoked = serde_json::to_vec(&serde_json::json!({
        "trustRoot": root_digest.to_string(),
        "signer": grant.credential_digest().to_string(),
        "revoked": true,
    }))?;
    let revoked_digest = Sha256Digest::hash_content(&revoked);
    let mut rotated_policy = policy.clone();
    rotated_policy.required_material.remove(&revocation_digest);
    rotated_policy
        .required_material
        .insert(revoked_digest, VerificationMaterialRole::Revocation);
    let rotated_eligibility = rotated_policy
        .eligibility
        .as_mut()
        .ok_or("fixture eligibility")?;
    rotated_eligibility
        .material_validity
        .remove(&revocation_digest);
    rotated_eligibility
        .material_validity
        .insert(revoked_digest, validity);
    let rotated_pin = rotated_policy.digest()?;
    assert_ne!(rotated_pin, policy.digest()?);
    let rotated_provider = MeasuredProvider {
        configuration: configured_baseline::configuration_with_pins(
            authority_request,
            &provider.material,
            configured_baseline::evaluator_identity()?,
            rotated_pin,
        )?,
        material: provider.material.clone(),
        observation: provider.observation.clone(),
        verifier: Some(&adapter),
    };
    let rotated_prepared = prepare_protected_obligations(
        graph,
        authority_request.mode,
        &input,
        Some(&rotated_provider),
        Some(release_context),
    )?;
    let rotated_selection = prepare_expected_selections(graph, &rotated_prepared, None)?;
    let rotated_identities = prepare_obligation_identities(graph, &rotated_selection)?;
    let rotated_binding = VerificationBinding {
        trust_configuration: rotated_pin,
        evaluated_at: archived_at,
        obligation: rotated_identities
            .identities()
            .get(coordinate)
            .ok_or("rotated fixture obligation")?
            .digest(),
        ..binding.clone()
    };
    let rotated_coordinates = VerificationCoordinates {
        preparation: &rotated_prepared,
        identities: &rotated_identities,
        binding: &rotated_binding,
        ..coordinates
    };
    let stale_material =
        VerificationRequest::new(originals(), rotated_coordinates, &rotated_policy)?
            .with_signer_authorization(&grant)?;
    let stale_material = verify_protected_input(&stale_material, &adapter, archived_at)?;
    assert!(
        stale_material
            .assessment()
            .reasons()
            .contains(&VerificationReason::MissingDimension(
                VerificationDimension::Revocation
            ))
    );
    let revoked_request = VerificationRequest::new(
        VerificationOriginals {
            material: material_originals(bundle, root, root_digest, &revoked),
            ..originals()
        },
        rotated_coordinates,
        &rotated_policy,
    )?
    .with_signer_authorization(&grant)?;
    let revoked_report = verify_protected_input(&revoked_request, &adapter, archived_at)?;
    let revoked_reasons = revoked_report.assessment().reasons();
    for dimension in [
        VerificationDimension::Signature,
        VerificationDimension::Identity,
        VerificationDimension::Issuer,
        VerificationDimension::SignerAuthority,
        VerificationDimension::TemporalEligibility,
    ] {
        assert!(!revoked_reasons.contains(&VerificationReason::MissingDimension(dimension)));
        assert!(!revoked_reasons.contains(&VerificationReason::RejectedDimension(dimension)));
    }
    assert!(
        revoked_reasons.contains(&VerificationReason::RejectedDimension(
            VerificationDimension::Revocation
        ))
    );
    assert_eq!(revoked_report.effective_trust(), None);
    let historical_after_rotation = verify_historical_input(archived_request()?, &adapter)?;
    assert_eq!(historical_after_rotation.request(), archived.request());
    assert_eq!(historical_after_rotation.reasons(), archived.reasons());

    let expired_binding = VerificationBinding {
        evaluated_at: validity.expires_at,
        ..binding.clone()
    };
    let expired_request = VerificationRequest::new(
        originals(),
        VerificationCoordinates {
            binding: &expired_binding,
            ..coordinates
        },
        &policy,
    )?
    .with_signer_authorization(&grant)?;
    assert_ne!(expired_request.identity(), eligible_request.identity());
    let expired = verify_protected_input(&expired_request, &adapter, validity.expires_at)?;
    assert_eq!(expired.effective_trust(), None);
    assert!(
        expired
            .assessment()
            .reasons()
            .contains(&VerificationReason::RejectedDimension(
                VerificationDimension::Material
            ))
    );

    let mut missing_revocation = originals();
    missing_revocation.material.remove(&revocation_digest);
    let pending_material = VerificationRequest::new(missing_revocation, coordinates, &policy)?
        .with_signer_authorization(&grant)?;
    assert!(
        verify_protected_input(&pending_material, &adapter, time)?
            .assessment()
            .reasons()
            .contains(&VerificationReason::MissingDimension(
                VerificationDimension::Revocation
            ))
    );
    check_material_acquisition(&pending_material, revocation_digest, &revocation)?;

    let expired_binding = VerificationBinding {
        evaluated_at: validity.expires_at,
        ..binding.clone()
    };
    let expired = VerificationRequest::new(
        originals(),
        VerificationCoordinates {
            binding: &expired_binding,
            ..coordinates
        },
        &policy,
    )?
    .with_signer_authorization(&grant)?;
    let expired = verify_protected_input(&expired, &adapter, validity.expires_at)?;
    for check in [
        VerificationDimension::Material,
        VerificationDimension::Revocation,
    ] {
        assert!(
            expired
                .assessment()
                .reasons()
                .contains(&VerificationReason::RejectedDimension(check))
        );
    }
    let without_grant = VerificationRequest::new(originals(), coordinates, &policy)?;
    assert_ne!(without_grant.identity(), request.identity());
    assert!(
        verify_protected_input(&without_grant, &adapter, time)?
            .assessment()
            .reasons()
            .contains(&VerificationReason::MissingDimension(
                VerificationDimension::SignerAuthority
            ))
    );
    let unauthorized_purpose = VerificationBinding {
        object: VerificationObject::Candidate(release_context),
        ..binding.clone()
    };
    let unauthorized_repository = VerificationBinding {
        subject: EvidenceSubject::new(
            "https://example.com/another-fixture".parse()?,
            grant.repository_id,
            grant.scope.clone(),
            binding.subject.source_commit().clone(),
            None,
            None,
            configuration,
        ),
        ..binding.clone()
    };
    let unauthorized_request = VerificationRequest::new(
        originals(),
        VerificationCoordinates {
            binding: &unauthorized_purpose,
            ..coordinates
        },
        &policy,
    )?
    .with_signer_authorization(&grant)?;
    let unauthorized = verify_protected_input(&unauthorized_request, &adapter, time)?;
    assert!(
        unauthorized
            .assessment()
            .reasons()
            .contains(&VerificationReason::RejectedDimension(
                VerificationDimension::SignerAuthority
            ))
    );
    assert!(
        !unauthorized
            .assessment()
            .reasons()
            .contains(&VerificationReason::RejectedDimension(
                VerificationDimension::Signature
            ))
    );
    assert!(
        !unauthorized
            .assessment()
            .reasons()
            .contains(&VerificationReason::MissingDimension(
                VerificationDimension::Signature
            ))
    );
    assert!(matches!(
        VerificationRequest::new(
            originals(),
            VerificationCoordinates {
                binding: &unauthorized_repository,
                ..coordinates
            },
            &policy,
        ),
        Err(VerificationError::InvalidRequest)
    ));
    let substituted_grant = SignerAuthorization {
        purpose: SignerPurpose::Candidate,
        ..grant.clone()
    };
    assert!(matches!(
        VerificationRequest::new(originals(), coordinates, &policy)?
            .with_signer_authorization(&substituted_grant),
        Err(VerificationError::InvalidRequest)
    ));

    let mut wrong_digest: serde_json::Value = serde_json::from_slice(bundle)?;
    wrong_digest["messageSignature"]["messageDigest"]["digest"] =
        serde_json::Value::String(format!("{}=", "A".repeat(43)));
    let mut wrong_algorithm: serde_json::Value = serde_json::from_slice(bundle)?;
    wrong_algorithm["messageSignature"]["messageDigest"]["algorithm"] =
        serde_json::Value::String("SHA2_512".to_owned());
    wrong_algorithm["messageSignature"]["messageDigest"]["digest"] =
        serde_json::Value::String(format!("{}==", "A".repeat(86)));
    let mut wrong_signature: serde_json::Value = serde_json::from_slice(bundle)?;
    let signature = wrong_signature["messageSignature"]["signature"]
        .as_str()
        .ok_or("test fixture signature")?;
    let lead = if signature.starts_with('A') { 'B' } else { 'A' };
    wrong_signature["messageSignature"]["signature"] =
        serde_json::Value::String(format!("{lead}{}", &signature[1..]));
    for (payload, bundle) in [
        (b"different payload".as_slice(), bundle.to_vec()),
        (message.as_slice(), b"not a bundle".to_vec()),
        (message.as_slice(), serde_json::to_vec(&wrong_digest)?),
        (message.as_slice(), serde_json::to_vec(&wrong_algorithm)?),
        (message.as_slice(), serde_json::to_vec(&wrong_signature)?),
    ] {
        let request = VerificationRequest::new(
            VerificationOriginals {
                payload,
                payload_digest: Sha256Digest::hash_content(payload),
                material: material_originals(&bundle, root, root_digest, &revocation),
            },
            coordinates,
            &policy,
        )?;
        let actual = verify_protected_input(&request, &adapter, time)?;
        assert_eq!(actual.assessment().status(), VerificationStatus::Unknown);
        assert!(
            actual
                .assessment()
                .reasons()
                .contains(&VerificationReason::RejectedDimension(
                    VerificationDimension::Signature
                ))
        );
    }
    for (role, replace_original) in [
        (VerificationMaterialRole::TrustRoots, false),
        (VerificationMaterialRole::Bundle, false),
        (VerificationMaterialRole::TrustRoots, true),
    ] {
        let mut substituted = originals();
        if replace_original {
            substituted
                .material
                .retain(|_, original| original.role != role);
        }
        let bytes = b"other material";
        substituted.material.insert(
            Sha256Digest::hash_content(bytes),
            VerificationMaterial { role, bytes },
        );
        let request = VerificationRequest::new(substituted, coordinates, &policy)?;
        let actual = verify_protected_input(&request, &adapter, time)?;
        assert!(
            actual
                .assessment()
                .reasons()
                .contains(&VerificationReason::RejectedDimension(
                    VerificationDimension::Signature
                ))
        );
    }
    let mut missing_bundle = originals();
    missing_bundle
        .material
        .retain(|_, item| item.role != VerificationMaterialRole::Bundle);
    let missing_bundle = VerificationRequest::new(missing_bundle, coordinates, &policy)?;
    assert!(
        verify_protected_input(&missing_bundle, &adapter, time)?
            .assessment()
            .reasons()
            .contains(&VerificationReason::MissingDimension(
                VerificationDimension::Signature
            ))
    );
    let claimed_evidence = VerificationBinding {
        object: VerificationObject::Evidence(eqm_domain::SemanticEvidenceDigest::hash_content(
            b"unrelated semantic result",
        )),
        ..binding.clone()
    };
    assert!(matches!(
        VerificationRequest::new(
            originals(),
            VerificationCoordinates {
                binding: &claimed_evidence,
                ..coordinates
            },
            &policy
        ),
        Err(VerificationError::InvalidRequest)
    ));
    let diagnostic_request = request;
    let request = VerificationRequest::for_release_record(
        VerificationOriginals {
            payload: &record_original,
            payload_digest: Sha256Digest::hash_content(&record_original),
            material: material_originals(bundle, root, root_digest, &revocation),
        },
        coordinates,
        &policy,
        &eqm_engine::ReleaseSubject::from(&typed_release),
    )?
    .with_signer_authorization(&grant)?;
    let mut observed = observed;
    observed.request = request.identity();
    adapter.result.replace(Some(observed.clone()));
    let report = verify_protected_input(&request, &adapter, time)?;
    assert_eq!(report.request(), request.identity());
    assert_eq!(
        report.assessment().status(),
        VerificationStatus::MeetsMinimum
    );
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        use eqm_application::authority::EvaluatorObservation;

        let mut other_evaluator = configured_baseline::evaluator_identity()?;
        other_evaluator.configuration = Sha256Digest::hash_content(b"other evaluator settings");
        let other_provider = MeasuredProvider {
            configuration: configured_baseline::configuration_with_pins(
                authority_request,
                &provider.material,
                other_evaluator.clone(),
                policy.digest()?,
            )?,
            material: provider.material.clone(),
            observation: Some(EvaluatorObservation::from_operator(
                authority_request,
                other_evaluator,
            )),
            verifier: Some(&adapter),
        };
        let other_prepared = prepare_protected_obligations(
            graph,
            authority_request.mode,
            &input,
            Some(&other_provider),
            Some(release_context),
        )?;
        let other_selected = prepare_expected_selections(graph, &other_prepared, None)?;
        let other_identities = prepare_obligation_identities(graph, &other_selected)?;
        let other_binding = VerificationBinding {
            obligation: other_identities
                .identities()
                .get(coordinate)
                .ok_or("other evaluator obligation")?
                .digest(),
            ..binding.clone()
        };
        let other_request = VerificationRequest::for_release_record(
            VerificationOriginals {
                payload: &record_original,
                payload_digest: Sha256Digest::hash_content(&record_original),
                material: material_originals(bundle, root, root_digest, &revocation),
            },
            VerificationCoordinates {
                preparation: &other_prepared,
                identities: &other_identities,
                binding: &other_binding,
                ..coordinates
            },
            &policy,
            &eqm_engine::ReleaseSubject::from(&typed_release),
        )?
        .with_signer_authorization(&grant)?;
        check_retained_verification(&request, &report, &other_request, &adapter, time)?;
    }
    let mut diagnostic = adapter.fixture_result()?.clone();
    diagnostic.request = diagnostic_request.identity();
    adapter.result.replace(Some(diagnostic));
    assert_eq!(
        verify_protected_input(&diagnostic_request, &adapter, time)?.effective_trust(),
        None
    );
    let subject = &binding.subject;
    for (commit, build, artifact, config) in [
        (
            "b".repeat(40).parse()?,
            subject.build_id().cloned(),
            subject.artifact_digest(),
            configuration,
        ),
        (
            subject.source_commit().clone(),
            Some(SelectorText::new("unexpected build")?),
            subject.artifact_digest(),
            configuration,
        ),
        (
            subject.source_commit().clone(),
            subject.build_id().cloned(),
            Some(Sha256Digest::hash_content(b"unexpected artifact")),
            configuration,
        ),
        (
            subject.source_commit().clone(),
            subject.build_id().cloned(),
            subject.artifact_digest(),
            Sha256Digest::hash_content(b"unexpected target configuration"),
        ),
    ] {
        adapter.result.replace(Some(observed.clone()));
        let changed_subject = EvidenceSubject::new(
            subject.repository().clone(),
            subject.repository_id_digest(),
            subject.scope().clone(),
            commit,
            build,
            artifact,
            config,
        );
        adapter.fixture_result()?.subject = Some(changed_subject.clone());
        assert!(
            verify_protected_input(&request, &adapter, time)?
                .assessment()
                .reasons()
                .contains(&VerificationReason::RejectedDimension(
                    VerificationDimension::Subject
                ))
        );
        let changed_binding = VerificationBinding {
            subject: changed_subject,
            ..binding.clone()
        };
        assert!(matches!(
            VerificationRequest::new(
                originals(),
                VerificationCoordinates {
                    binding: &changed_binding,
                    ..coordinates
                },
                &policy
            ),
            Err(VerificationError::InvalidRequest)
        ));
    }
    adapter.result.replace(Some(observed.clone()));
    adapter.fixture_result()?.subject = Some(unauthorized_repository.subject.clone());
    assert!(
        verify_protected_input(&request, &adapter, time)?
            .assessment()
            .reasons()
            .contains(&VerificationReason::RejectedDimension(
                VerificationDimension::Subject
            ))
    );
    adapter.result.replace(Some(observed.clone()));
    adapter.fixture_result()?.grouped_subject =
        Some(Sha256Digest::hash_content(b"unexpected subject group"));
    assert!(
        verify_protected_input(&request, &adapter, time)?
            .assessment()
            .reasons()
            .contains(&VerificationReason::RejectedDimension(
                VerificationDimension::Subject
            ))
    );
    adapter.result.replace(Some(observed.clone()));
    adapter.fixture_result()?.producer = Some("producer://ci/fixture/other_producer".parse()?);
    assert!(
        verify_protected_input(&request, &adapter, time)?
            .assessment()
            .reasons()
            .contains(&VerificationReason::RejectedDimension(
                VerificationDimension::Producer
            ))
    );
    adapter.result.replace(Some(observed.clone()));
    let mut extra_parameter = parameters.clone();
    extra_parameter.insert(
        SelectorText::new("unapproved_parameter")?,
        SelectorText::new("unexpected")?,
    );
    adapter.fixture_result()?.builder_parameters = Some(extra_parameter);
    adapter.fixture_result()?.selection = Some(ExpectedSelectionManifestDigest::hash_content(
        b"foreign selection",
    ));
    adapter
        .fixture_result()?
        .checks
        .remove(&VerificationDimension::Producer);
    adapter
        .fixture_result()?
        .checks
        .remove(&VerificationDimension::ExecutionContext);
    let refused = verify_protected_input(&request, &adapter, time)?;
    for dimension in [
        VerificationDimension::Producer,
        VerificationDimension::ExecutionContext,
    ] {
        assert!(
            refused
                .assessment()
                .reasons()
                .contains(&VerificationReason::RejectedDimension(dimension))
        );
    }
    adapter.result.replace(Some(observed.clone()));
    adapter.fixture_result()?.signer_identity_kind = Some(SignerIdentityKind::Uri);
    assert!(
        verify_protected_input(&request, &adapter, time)?
            .assessment()
            .reasons()
            .contains(&VerificationReason::RejectedDimension(
                VerificationDimension::SignerAuthority
            ))
    );
    adapter.result.replace(Some(observed.clone()));
    adapter.fixture_result()?.authenticated_signing_times = BTreeSet::from([validity.expires_at]);
    assert!(
        verify_protected_input(&request, &adapter, time)?
            .assessment()
            .reasons()
            .contains(&VerificationReason::RejectedDimension(
                VerificationDimension::TemporalEligibility
            ))
    );
    for dimension in VerificationDimension::ALL {
        adapter.result.replace(Some(observed.clone()));
        adapter.fixture_result()?.checks.remove(&dimension);
        let report = verify_protected_input(&request, &adapter, time)?;
        assert_eq!(report.assessment().status(), VerificationStatus::Unknown);
        assert!(
            report
                .assessment()
                .reasons()
                .contains(&VerificationReason::MissingDimension(dimension))
        );
    }
    adapter.result.replace(Some(observed.clone()));
    adapter.fixture_result()?.builder = Some("producer://ci/fixture/wrong_builder".parse()?);
    assert_eq!(
        verify_protected_input(&request, &adapter, time)?
            .assessment()
            .status(),
        VerificationStatus::Rejected,
    );
    adapter.result.replace(Some(observed.clone()));
    adapter.fixture_result()?.issuer = None;
    assert_eq!(
        verify_protected_input(&request, &adapter, time)?
            .assessment()
            .status(),
        VerificationStatus::Unknown,
    );
    let wrong_policy = VerificationPolicy {
        issuer: SelectorText::new("another issuer")?,
        ..policy.clone()
    };
    assert!(matches!(
        VerificationRequest::new(originals(), coordinates, &wrong_policy),
        Err(VerificationError::InvalidRequest)
    ));
    let substituted = VerificationOriginals {
        payload: b"s",
        ..originals()
    };
    assert!(matches!(
        VerificationRequest::new(substituted, coordinates, &policy),
        Err(VerificationError::InvalidRequest)
    ));
    let unrelated = VerificationBinding {
        subject: EvidenceSubject::new(
            binding.subject.repository().clone(),
            binding.subject.repository_id_digest(),
            EvidenceScopeSubject::Target(TargetId::new("ios")?),
            binding.subject.source_commit().clone(),
            None,
            None,
            configuration,
        ),
        ..binding.clone()
    };
    assert!(matches!(
        VerificationRequest::new(
            originals(),
            VerificationCoordinates {
                binding: &unrelated,
                ..coordinates
            },
            &policy
        ),
        Err(VerificationError::InvalidRequest)
    ));
    let mut wrong_material = originals();
    wrong_material
        .material
        .get_mut(&root_digest)
        .ok_or("fixture trust roots")?
        .role = VerificationMaterialRole::Timestamp;
    let wrong_material = VerificationRequest::new(wrong_material, coordinates, &policy)?;
    adapter.result.replace(Some(observed.clone()));
    adapter.fixture_result()?.request = wrong_material.identity();
    adapter.fixture_result()?.material = Some(
        wrong_material
            .originals()
            .material
            .iter()
            .map(|(digest, original)| (*digest, original.role))
            .collect(),
    );
    assert!(
        verify_protected_input(&wrong_material, &adapter, time)?
            .assessment()
            .reasons()
            .contains(&VerificationReason::RejectedDimension(
                VerificationDimension::Material
            ))
    );
    let unregistered = VerificationFixtureAdapter::new(program);
    assert!(matches!(
        verify_protected_input(&request, &unregistered, time),
        Err(VerificationError::MissingVerifier)
    ));
    let without_adapter = MeasuredProvider {
        configuration: provider.configuration.clone(),
        material: provider.material.clone(),
        observation: provider.observation.clone(),
        verifier: None,
    };
    let without_adapter = prepare_protected_obligations(
        graph,
        authority_request.mode,
        &input,
        Some(&without_adapter),
        Some(release_context),
    )?;
    let without_adapter_request = VerificationRequest::new(
        originals(),
        VerificationCoordinates {
            preparation: &without_adapter,
            ..coordinates
        },
        &policy,
    )?;
    assert!(matches!(
        verify_protected_input(&without_adapter_request, &adapter, time),
        Err(VerificationError::MissingVerifier)
    ));
    adapter.result.replace(Some(observed));
    adapter.fixture_result()?.request = Sha256Digest::hash_content(b"another request");
    assert!(matches!(
        verify_protected_input(&request, &adapter, time),
        Err(VerificationError::ForeignResult)
    ));
    Ok(())
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn check_retained_verification(
    request: &eqm_application::VerificationRequest<'_>,
    report: &eqm_application::VerificationReport,
    other_evaluator_request: &eqm_application::VerificationRequest<'_>,
    verifier: &VerificationFixtureAdapter,
    time: UtcInstant,
) -> Result<(), Box<dyn Error>> {
    use eqm_application::storage::sqlite::{StoreEvidenceIndex, VerificationReceiptError};
    use eqm_application::storage::{InstallError, StoreLocation, initialize_store_roots};
    use eqm_domain::RawObjectDigest;
    use std::os::unix::fs::PermissionsExt;

    let temporary = tempfile::tempdir()?;
    let repository = temporary.path().canonicalize()?;
    let store = initialize_store_roots(StoreLocation::Development {
        repository: &repository,
    })?;
    let receipt = {
        let mut index = StoreEvidenceIndex::open(&store)?;
        let receipt = index.commit_checked_verification(request, report)?;
        assert_eq!(index.commit_checked_verification(request, report)?, receipt);
        receipt
    };
    let mut index = StoreEvidenceIndex::open(&store)?;
    let checked = index.replay_checked_verification(receipt, request, verifier, time)?;
    assert_eq!(checked.request(), report.request());
    assert_eq!(checked.evaluator_receipt(), report.evaluator_receipt());
    assert_eq!(checked.assessment(), report.assessment());
    assert_eq!(checked.payload_digest(), report.payload_digest());
    assert_eq!(checked.effective_trust(), report.effective_trust());
    assert_eq!(
        other_evaluator_request.originals().payload,
        request.originals().payload
    );
    assert_ne!(other_evaluator_request.identity(), request.identity());
    let mut other_observation = verifier.fixture_result()?.clone();
    other_observation.request = other_evaluator_request.identity();
    let before = verifier.result.replace(Some(other_observation));
    let other_report =
        eqm_application::verify_protected_input(other_evaluator_request, verifier, time)?;
    assert_eq!(other_report.effective_trust(), report.effective_trust());
    assert_ne!(other_report.evaluator_receipt(), report.evaluator_receipt());
    let refused =
        index.replay_checked_verification(receipt, other_evaluator_request, verifier, time);
    verifier.result.replace(before);
    assert!(matches!(
        refused,
        Err(VerificationReceiptError::WrongContext)
    ));
    let mut different = verifier.fixture_result()?.clone();
    different.producer = Some("producer://ci/fixture/substituted".parse()?);
    let before = verifier.result.replace(Some(different));
    let refused = index.replay_checked_verification(receipt, request, verifier, time);
    verifier.result.replace(before);
    assert!(matches!(
        refused,
        Err(VerificationReceiptError::WrongContext)
    ));
    assert!(matches!(
        index.replay_checked_verification(
            receipt,
            request,
            verifier,
            "2026-12-31T00:00:00Z".parse()?,
        ),
        Err(VerificationReceiptError::Verification(
            eqm_application::VerificationError::EvaluationTimeMismatch
        ))
    ));
    let material = request
        .originals()
        .material
        .values()
        .next()
        .ok_or("fixture material")?;
    for digest in [
        receipt,
        RawObjectDigest::hash_content(request.originals().payload),
        RawObjectDigest::hash_content(material.bytes),
    ] {
        let path = repository
            .join(".eqm/store/objects")
            .join(digest.to_string());
        let original = fs::read(&path)?;
        assert_eq!(RawObjectDigest::hash_content(&original), digest);
        let mut changed = original.clone();
        changed[0] ^= 1;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        fs::write(&path, changed)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400))?;
        let refused = index.replay_checked_verification(receipt, request, verifier, time);
        assert!(matches!(
            refused,
            Err(VerificationReceiptError::Object(InstallError::Collision))
        ));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        fs::write(&path, original)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400))?;
        assert_eq!(
            index
                .replay_checked_verification(receipt, request, verifier, time)?
                .assessment(),
            report.assessment()
        );
    }
    Ok(())
}

fn check_material_acquisition(
    request: &eqm_application::VerificationRequest<'_>,
    digest: eqm_domain::Sha256Digest,
    bytes: &[u8],
) -> Result<(), Box<dyn Error>> {
    use eqm_application::VerificationMaterialRole;
    use eqm_application::acquisition::{
        MaterialAcquisitionBudget, MaterialAcquisitionError, MaterialAcquisitionLimits,
        VerificationMaterialSource,
    };
    use eqm_domain::Sha256Digest;
    use eqm_runner::CancellationToken;
    use std::time::{Duration, Instant};

    struct MaterialSource<'a> {
        requested: &'a Cell<usize>,
        bytes: &'a [u8],
        cancel_after_chunk: bool,
    }
    impl VerificationMaterialSource for MaterialSource<'_> {
        fn stream(
            &self,
            _digest: Sha256Digest,
            role: VerificationMaterialRole,
            limits: MaterialAcquisitionLimits<'_>,
            receive: &mut dyn FnMut(&[u8]) -> Result<(), MaterialAcquisitionError>,
        ) -> Result<(), MaterialAcquisitionError> {
            limits.check()?;
            assert_eq!(role, VerificationMaterialRole::Revocation);
            self.requested.set(self.requested.get() + 1);
            receive(self.bytes)?;
            if self.cancel_after_chunk {
                limits.cancellation.cancel();
            }
            Ok(())
        }
    }
    let requested = Cell::new(0);
    let source = MaterialSource {
        requested: &requested,
        bytes,
        cancel_after_chunk: false,
    };
    let cancellation = CancellationToken::default();
    let limits = MaterialAcquisitionLimits {
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation: &cancellation,
    };
    let mut budget = MaterialAcquisitionBudget::new(2);
    assert_eq!(
        budget.acquire(request, digest, limits, None),
        Err(MaterialAcquisitionError::Denied)
    );
    assert_eq!(
        budget.acquire(
            request,
            Sha256Digest::hash_content(b"foreign material"),
            limits,
            Some(&source)
        ),
        Err(MaterialAcquisitionError::Denied)
    );
    assert_eq!(requested.get(), 0);
    let expired = MaterialAcquisitionLimits {
        deadline: Instant::now(),
        ..limits
    };
    assert_eq!(
        budget.acquire(request, digest, expired, Some(&source)),
        Err(MaterialAcquisitionError::Deadline)
    );
    let ended = CancellationToken::default();
    ended.cancel();
    let cancelled = MaterialAcquisitionLimits {
        cancellation: &ended,
        ..limits
    };
    assert_eq!(
        budget.acquire(request, digest, cancelled, Some(&source)),
        Err(MaterialAcquisitionError::Cancelled)
    );
    assert_eq!(requested.get(), 0);
    assert_eq!(
        budget.acquire(request, digest, limits, Some(&source))?,
        bytes
    );
    let substituted = MaterialSource {
        requested: &requested,
        bytes: b"unrelated snapshot",
        cancel_after_chunk: false,
    };
    assert_eq!(
        budget.acquire(request, digest, limits, Some(&substituted)),
        Err(MaterialAcquisitionError::Digest)
    );
    assert_eq!(requested.get(), 2);
    assert_eq!(
        budget.acquire(request, digest, limits, Some(&source)),
        Err(MaterialAcquisitionError::Attempts)
    );
    let mut budget = MaterialAcquisitionBudget::new(1);
    let empty = MaterialSource {
        requested: &requested,
        bytes: &[],
        cancel_after_chunk: false,
    };
    assert_eq!(
        budget.acquire(request, digest, limits, Some(&empty)),
        Err(MaterialAcquisitionError::Digest)
    );
    assert_eq!(
        budget.acquire(request, digest, limits, Some(&source)),
        Err(MaterialAcquisitionError::Attempts)
    );
    assert_eq!(requested.get(), 3);
    let mut budget = MaterialAcquisitionBudget::new(1);
    let late_cancel = MaterialSource {
        cancel_after_chunk: true,
        ..source
    };
    assert_eq!(
        budget.acquire(request, digest, limits, Some(&late_cancel)),
        Err(MaterialAcquisitionError::Cancelled)
    );
    assert_eq!(requested.get(), 4);
    Ok(())
}

#[test]
fn protected_preparation_requires_a_real_capability_and_exact_context() -> Result<(), Box<dyn Error>>
{
    let repository = example()?;
    let session = prepare(
        &SessionRequest::new(None, evaluation_time()?),
        repository.path(),
    )?;
    let input = exact_selection()?;
    assert!(matches!(
        prepare_protected_obligations(
            session.finalized(),
            EvaluationMode::Release,
            &input,
            None,
            None
        ),
        Err(ProtectedPreparationError::Authority(
            AuthorityError::MissingProvider
        ))
    ));
    let provider = ProtectedGraph {
        graph: session.finalized().clone(),
        selection: input.clone(),
        calls: Cell::new(0),
        scope_bindings: eqm_domain::RequirementScenarioBindings::new(Vec::new())?,
    };
    assert!(matches!(
        prepare_protected_obligations(
            session.finalized(),
            EvaluationMode::Development,
            &input,
            Some(&provider),
            None
        ),
        Err(ProtectedPreparationError::DevelopmentMode)
    ));
    assert_eq!(provider.calls.get(), 0);
    let context = eqm_domain::Sha256Digest::hash_content(b"validated release record");
    let prepared = prepare_protected_obligations(
        session.finalized(),
        EvaluationMode::Release,
        &input,
        Some(&provider),
        Some(context),
    )?;
    assert_eq!(provider.calls.get(), 1);
    assert_eq!(prepared.selection().mode(), EvaluationMode::Release);
    assert_eq!(
        prepared.selection().origin(),
        AuthorityOrigin::ProtectedBaseline
    );
    assert!(!prepared.derivation().obligations.is_empty());
    assert!(
        prepared
            .derivation()
            .obligations
            .keys()
            .all(|key| key.release_context == Some(context))
    );

    // Same visible IDs cannot conceal different independently loaded definitions.
    let foreign = example()?;
    let path = foreign
        .path()
        .join("eqm/contracts/auth.signup.identifier.toml");
    fs::write(
        &path,
        fs::read_to_string(&path)?.replace(
            "Email is selected when the surface is first presented.",
            "Email must be selected when the surface is first presented.",
        ),
    )?;
    let foreign_session = prepare(
        &SessionRequest::new(None, evaluation_time()?),
        foreign.path(),
    )?;
    assert_ne!(
        foreign_session.finalized().graph(),
        session.finalized().graph()
    );
    let foreign_provider = ProtectedGraph {
        graph: foreign_session.finalized().clone(),
        selection: input.clone(),
        calls: Cell::new(0),
        scope_bindings: eqm_domain::RequirementScenarioBindings::new(Vec::new())?,
    };
    assert!(matches!(
        prepare_protected_obligations(
            session.finalized(),
            EvaluationMode::Release,
            &input,
            Some(&foreign_provider),
            Some(context)
        ),
        Err(ProtectedPreparationError::CandidateMismatch)
    ));
    assert_eq!(foreign_provider.calls.get(), 1);
    Ok(())
}

#[test]
fn protected_omissions_reject_before_loading_authority() -> Result<(), Box<dyn Error>> {
    let repository = example()?;
    let session = prepare(
        &SessionRequest::new(None, evaluation_time()?),
        repository.path(),
    )?;
    let mut provider = ProtectedGraph {
        graph: session.finalized().clone(),
        selection: exact_selection()?,
        calls: Cell::new(0),
        scope_bindings: eqm_domain::RequirementScenarioBindings::new(Vec::new())?,
    };
    let policy = Some(PolicyReference::new(
        PolicyId::new("consumer.critical_flow")?,
        Some(Revision::new(1)?),
    ));
    let profile = ProfileSelection::new(
        ProfileId::new("audience.default")?,
        Some(Revision::new(1)?),
        vec![(
            DimensionId::new("region")?,
            Some(SymbolicValueId::new("us")?),
        )],
    );
    for (index, (input, expected)) in [
        (typed(None, vec![profile.clone()]), "policy ID"),
        (
            typed(
                Some(PolicyReference::new(
                    PolicyId::new("consumer.critical_flow")?,
                    None,
                )),
                vec![profile.clone()],
            ),
            "explicit exact revision",
        ),
        (typed(policy.clone(), vec![]), "explicitly selected"),
        (
            typed(
                policy.clone(),
                vec![ProfileSelection::new(
                    ProfileId::new("audience.default")?,
                    None,
                    profile.values().to_vec(),
                )],
            ),
            "explicit exact revision",
        ),
        (
            typed(
                policy,
                vec![ProfileSelection::new(
                    ProfileId::new("audience.default")?,
                    Some(Revision::new(1)?),
                    vec![],
                )],
            ),
            "DimensionSelectionRequired",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let error = prepare_protected_obligations(
            session.finalized(),
            EvaluationMode::Release,
            &input,
            Some(&provider),
            None,
        )
        .err()
        .ok_or("protected omission was admitted")?;
        assert!(
            matches!(error, ProtectedPreparationError::Preparation(_)),
            "{error}"
        );
        assert!(error.to_string().contains(expected), "{expected}: {error}");
        let exact_cause = match (index, &error) {
            (
                0,
                ProtectedPreparationError::Preparation(
                    ObligationPreparationError::SelectionPreparation(
                        SelectionPreparationError::PolicyIdRequired,
                    ),
                ),
            ) => true,
            (
                1,
                ProtectedPreparationError::Preparation(
                    ObligationPreparationError::SelectionPreparation(
                        SelectionPreparationError::PolicyRevisionRequired { id },
                    ),
                ),
            ) => id.as_str() == "consumer.critical_flow",
            (
                2,
                ProtectedPreparationError::Preparation(
                    ObligationPreparationError::SelectionPreparation(
                        SelectionPreparationError::ProfileSelectionRequired { id },
                    ),
                ),
            ) => id.as_str() == "audience.default",
            (
                3,
                ProtectedPreparationError::Preparation(
                    ObligationPreparationError::SelectionPreparation(
                        SelectionPreparationError::ProfileRevisionRequired { id },
                    ),
                ),
            ) => id.as_str() == "audience.default",
            (
                4,
                ProtectedPreparationError::Preparation(ObligationPreparationError::Selection(
                    SelectionError::DimensionSelectionRequired,
                )),
            ) => true,
            _ => false,
        };
        assert!(exact_cause, "{index}: wrong typed cause: {error}");
    }
    assert_eq!(provider.calls.get(), 0);
    // An explicitly unknown value remains unknown rather than using a default.
    let unknown = typed(
        Some(PolicyReference::new(
            PolicyId::new("consumer.critical_flow")?,
            Some(Revision::new(1)?),
        )),
        vec![ProfileSelection::new(
            ProfileId::new("audience.default")?,
            Some(Revision::new(1)?),
            vec![(DimensionId::new("region")?, None)],
        )],
    );
    assert!(matches!(
        prepare_protected_obligations(
            session.finalized(),
            EvaluationMode::Release,
            &unknown,
            Some(&provider),
            None,
        ),
        Err(ProtectedPreparationError::CandidateSelectionMismatch)
    ));
    provider.selection = unknown.clone();
    let prepared = prepare_protected_obligations(
        session.finalized(),
        EvaluationMode::Release,
        &unknown,
        Some(&provider),
        None,
    )?;
    assert_eq!(
        prepared.selection().profiles()[&ProfileId::new("audience.default")?].values()
            [&DimensionId::new("region")?],
        None
    );
    Ok(())
}

fn copy_directory(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_directory(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn example() -> Result<tempfile::TempDir, Box<dyn Error>> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/android-ios");
    let repository = tempfile::tempdir()?;
    copy_directory(&source, repository.path())?;
    fs::create_dir(repository.path().join(".git"))?;
    Ok(repository)
}

fn evaluation_time() -> Result<UtcInstant, Box<dyn Error>> {
    Ok("2026-01-02T03:04:05Z".parse()?)
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
#[test]
fn provider_only_release_support_verifies_and_freezes_for_the_exact_depender()
-> Result<(), Box<dyn Error>> {
    use eqm_application::authority::{AuthorityProgram, BaselineMaterial};
    use eqm_application::evaluation::{
        FrozenVerificationReports, prepare_frozen_release_participant_inputs,
    };
    use eqm_application::storage::sqlite::{
        FreezeEvaluationError, FreezeEvaluationRequest, FrozenSupportingInput,
        FrozenVerificationInput, ReadOnlyEvidenceIndex, StoreEvidenceIndex,
        SupportingRecordExpectation,
    };
    use eqm_application::storage::{
        StoreLocation, initialize_store_roots, install_staged_evidence_object,
        open_read_only_store, stage_evidence_object,
    };
    use eqm_application::trust::{
        MaterialValidity, SignerAuthorization, SignerIdentityKind, SignerPurpose,
        VerificationEligibility, grouped_signer_scope_digest, verification_subject_digest,
    };
    use eqm_application::{
        AdapterVerification, VerificationCoordinates, VerificationError, VerificationMaterial,
        VerificationMaterialRole, VerificationOriginals, VerificationPolicy, VerificationRequest,
        prepare_expected_selections, prepare_obligation_identities, verify_protected_input,
    };
    use eqm_domain::*;
    use eqm_engine::{
        CoverageSubjectManifest, ReleaseSubject, ScopeSubject, VerificationBinding,
        VerificationCheck, VerificationDimension, VerificationObject,
    };
    use eqm_protocol::{
        CheckedSubjectManifestV2, ExpectedSubjectAxis, ExpectedSubjectConfiguration,
        ExpectedSubjectContext, SubjectMatchMode, WireUint, match_subjects,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::Write;
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    let repository = example()?;
    let root = repository.path();
    let config = root.join("eqm.toml");
    let workspace = fs::read_to_string(&config)?
        .replace(
            "[targets.android]",
            "[targets.android]\ndepends_on = [\"ios\"]",
        )
        .replace(
            "[targets.ios]",
            "[targets.ios]\nproviders = [\"provider.fixture\"]",
        );
    fs::write(
        config,
        format!(
            "{workspace}\n[targets.web]\nroot = \"apps/web\"\nplatform = \"web\"\nframework = \"fixture\"\nowners = [\"owner://team/web\"]\n"
        ),
    )?;
    fs::create_dir_all(root.join("apps/web"))?;
    let contracts = root.join("eqm/contracts");
    let requirement = contracts.join("auth.signup.identifier.toml");
    fs::write(
        &requirement,
        fs::read_to_string(&requirement)?.replace("each_target", "end_to_end"),
    )?;
    let provider_id = ProviderId::new("provider.fixture")?;
    fs::write(
        contracts.join("provider.fixture.toml"),
        format!(
            "schema = \"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/provider.schema.json\"\nid = \"{provider_id}\"\nconfiguration_digest = \"{}\"\nowners = [\"owner://team/providers\"]\n",
            Sha256Digest::hash_content(b"provider configuration"),
        ),
    )?;
    fs::write(
        contracts.join("scenario.provider_only.toml"),
        r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/scenario.schema.json"
id = "scenario.provider_only"
revision = 1
[[participants]]
id = "mailer"
role = "provider"
[participants.subject]
provider = "provider.fixture"
"#,
    )?;
    let time = evaluation_time()?;
    let session = prepare(&SessionRequest::new(None, time), root)?;
    let graph = session.finalized();
    let target = TargetId::new("android")?;
    let wrong_target = TargetId::new("web")?;
    let target_config = |target| {
        Ok::<_, Box<dyn Error>>(
            eqm_manifest::canonicalize_target_configuration_v2(
                graph
                    .graph()
                    .targets()
                    .get(target)
                    .ok_or("configured target")?,
            )?
            .digest(),
        )
    };
    let configuration = target_config(&target)?;
    let wrong_configuration = target_config(&wrong_target)?;
    let provider_configuration = eqm_manifest::canonicalize_provider_configuration_v2(
        graph
            .graph()
            .providers()
            .get(&provider_id)
            .ok_or("configured provider")?,
    )?
    .digest();
    let scenario = graph
        .graph()
        .scenarios()
        .values()
        .next()
        .ok_or("provider-only scenario")?;
    let requirement = FullRequirementId::new("account.create.signup.identifier#email_default")?;
    let scopes = RequirementScenarioBindings::new(vec![(
        requirement.clone(),
        ScenarioRef::new(scenario.id().clone(), scenario.revision()),
    )])?;
    let repository_id: RepositoryIdentity = "https://example.com/provider-only-fixture".parse()?;
    let commit: SourceCommit = "a".repeat(40).parse()?;
    let build = SelectorText::new("42")?;
    let artifact = Sha256Digest::hash_content(b"fixture artifact");
    let source = Sha256Digest::hash_content(b"fixture source");
    let repository_digest = Sha256Digest::hash_content(repository_id.as_str().as_bytes());
    let subject_for = |target: &TargetId, config: TargetConfigurationDigest| {
        EvidenceSubject::new(
            repository_id.clone(),
            repository_digest,
            EvidenceScopeSubject::Target(target.clone()),
            commit.clone(),
            Some(build.clone()),
            Some(artifact),
            config.as_digest(),
        )
    };
    let subject = subject_for(&target, configuration);
    let unassigned = subject_for(&wrong_target, wrong_configuration);
    let foreign_config = subject_for(&target, wrong_configuration);
    let occurrence = OccurrenceId::new("mailer")?;
    let provider_axis = ExpectedSubjectAxis {
        repository: repository_id.clone(),
        source_commit: commit.clone(),
        source_content_digest: Some(source),
        configuration: ExpectedSubjectConfiguration::Provider(provider_configuration),
        build_id: Some(build.clone()),
        artifact_digest: Some(artifact),
    };
    let entry = |id: &str, key: &str, config: String| {
        let mut entry = serde_json::json!({
            "occurrence": id, "repository": repository_id.as_str(), "source_commit": commit.as_str(),
            "source_content_digest": source.to_string(), "build_id": build.as_str(), "artifact_digest": artifact.to_string(),
        });
        entry[key] = serde_json::json!(config);
        entry
    };
    let manifest_bytes = |entries| {
        serde_json::to_vec(&serde_json::json!({
            "schema": eqm_protocol::SUBJECT_MANIFEST_SCHEMA_V2.to_string(), "id": "fixture.provider_only",
            "revision": WireUint::new(1), "entries": entries,
        }))
    };
    let provider_entry = entry(
        "mailer",
        "provider_configuration_digest",
        provider_configuration.to_string(),
    );
    let group = Arc::new(CoverageSubjectManifest {
        participants: scenario.participants().clone(),
        subjects: match_subjects(
            &CheckedSubjectManifestV2::from_bytes(&manifest_bytes(vec![provider_entry.clone()])?)?,
            &ExpectedSubjectContext::new([(occurrence.clone(), provider_axis.clone())])?,
            SubjectMatchMode::Completeness,
        )?,
    });
    assert!(
        group
            .participants
            .iter()
            .all(|actor| matches!(actor.subject(), ScenarioSubject::Provider(_)))
    );

    let producer: ProducerRef = "producer://ci/fixture/release".parse()?;
    let mut record = serde_json::json!({
        "schema": eqm_protocol::RELEASE_RECORD_SCHEMA.to_string(), "target": target.as_str(),
        "app_version": "1.0.0", "build_number": build.as_str(), "source_commit": commit.as_str(),
        "artifact_digest": artifact.to_string(), "channel": "production", "released_at": time.to_string(),
        "producer": producer.as_str(), "claimed_trust": "signed_ci",
    });
    let release_digest = Sha256Digest::hash_content(&serde_json::to_vec(&record)?);
    record["record_digest"] = serde_json::json!(release_digest.to_string());
    let release_bytes = serde_json::to_vec(&record)?;
    let (_, release_record) = eqm_protocol::ReleaseRecordDto::decode(&release_bytes)?;
    let release_subject = ReleaseSubject::from(&release_record);
    let grouped_digest = grouped_signer_scope_digest(&group);
    let grant = SignerAuthorization {
        signer: SelectorText::new("fixture signer")?,
        identity_kind: SignerIdentityKind::Email,
        issuer: SelectorText::new("fixture issuer")?,
        repository: repository_id.clone(),
        repository_id: repository_digest,
        scope: subject.scope().clone(),
        grouped_manifest: Some(grouped_digest),
        purpose: SignerPurpose::Release,
    };
    let roots = b"synthetic fixture roots";
    let roots_digest = Sha256Digest::hash_content(roots);
    let revocation = serde_json::to_vec(&serde_json::json!({
        "trustRoot": roots_digest.to_string(), "signer": grant.credential_digest().to_string(), "revoked": false,
    }))?;
    let revocation_digest = Sha256Digest::hash_content(&revocation);
    let validity = MaterialValidity {
        valid_from: "2025-01-01T00:00:00Z".parse()?,
        expires_at: "2099-01-01T00:00:00Z".parse()?,
    };
    let policy = VerificationPolicy {
        verifier: "producer://release/test_baseline/test-verifier".parse()?,
        signer: grant.signer.clone(),
        issuer: grant.issuer.clone(),
        signer_authorization: grant.digest()?,
        additional_signer_authorizations: BTreeSet::new(),
        builder: "producer://ci/fixture/builder".parse()?,
        builder_parameters: Some(BTreeMap::new()),
        // Admit all three claims by policy so the refusals exercise scope checks.
        subjects: [&subject, &unassigned, &foreign_config]
            .into_iter()
            .map(|subject| verification_subject_digest(subject, Some(&group)))
            .collect::<Result<_, _>>()?,
        eligibility: Some(VerificationEligibility {
            maximum_signature_age: DurationMillis::new(3_600_000)?,
            material_validity: BTreeMap::from([
                (roots_digest, validity),
                (revocation_digest, validity),
            ]),
        }),
        producer,
        required_material: BTreeMap::from([
            (roots_digest, VerificationMaterialRole::TrustRoots),
            (revocation_digest, VerificationMaterialRole::Revocation),
        ]),
    };
    let input = exact_selection()?;
    let authority_request =
        AuthorityRequest::new(EvaluationMode::Release).with_release_context(Some(release_digest));
    let material = BaselineMaterial {
        graph,
        scope_bindings: &scopes,
        selection: input.clone(),
        expected_selections: BTreeMap::new(),
    };
    let evaluator = configured_baseline::evaluator_identity()?;
    let adapter = VerificationFixtureAdapter::new(AuthorityProgram {
        identity: policy.verifier.clone(),
        artifact: Sha256Digest::hash_content(b"test-verifier"),
    });
    let mut authority = MeasuredProvider {
        configuration: configured_baseline::configuration_with_pins(
            authority_request,
            &material,
            evaluator.clone(),
            policy.digest()?,
        )?,
        material,
        observation: Some(
            eqm_application::authority::EvaluatorObservation::from_operator(
                authority_request,
                evaluator.clone(),
            ),
        ),
        verifier: Some(&adapter),
    };
    let draft = prepare_protected_obligations(
        graph,
        EvaluationMode::Release,
        &input,
        Some(&authority),
        Some(release_digest),
    )?;
    let key = draft
        .universe()
        .coordinates()
        .iter()
        .find(|key| key.requirement == requirement && key.facet == Facet::Behavior)
        .ok_or("provider-only obligation")?
        .clone();
    assert!(
        matches!(&key.subject, ScopeSubject::Scenario(scope) if scope.selected_targets().contains(&target) && !scope.selected_targets().contains(&wrong_target))
    );
    let definition = graph
        .graph()
        .bindings()
        .get(&BindingId::new("binding.android.auth_signup")?)
        .ok_or("fixture binding")?;
    let spec = definition
        .evidence()
        .get(&EvidenceSpecId::new("identifier_behavior")?)
        .ok_or("fixture specification")?;
    let expected = ExpectedSelectionManifest::new(
        ExpectedSelectionSource {
            binding: definition.id().clone(),
            binding_revision: definition.revision(),
            binding_digest: eqm_manifest::canonicalize_binding_v2(definition)?.digest(),
            specification: spec.id().clone(),
            specification_digest: eqm_manifest::canonicalize_evidence_spec_v2(spec)?.digest(),
            plan: "plan.fixture".parse()?,
            campaign: "campaign.fixture".parse()?,
        },
        EvidenceKind::Test,
        SelectionCountUnit::LogicalTestCase,
        vec![LogicalCaseId::new("case.fixture")?],
        vec![],
        false,
    )?;
    let selection_digest = eqm_manifest::canonicalize_expected_selection_v2(&expected)?.digest();
    let mut baseline_key = key.clone();
    baseline_key.release_context = None;
    baseline_key.release_record_digest = None;
    authority
        .material
        .expected_selections
        .insert(baseline_key, vec![expected]);
    authority.configuration = configured_baseline::configuration_with_pins(
        authority_request,
        &authority.material,
        evaluator,
        policy.digest()?,
    )?;
    let prepared = prepare_protected_obligations(
        graph,
        EvaluationMode::Release,
        &input,
        Some(&authority),
        Some(release_digest),
    )?;
    let identities = prepare_obligation_identities(
        graph,
        &prepare_expected_selections(graph, &prepared, None)?,
    )?;
    let binding = VerificationBinding {
        object: VerificationObject::Release(release_digest),
        obligation: identities.identities()[&key].digest(),
        subject: subject.clone(),
        grouped_subjects: Some(group.clone()),
        trust_configuration: policy.digest()?,
        evaluated_at: time,
    };
    let signature = b"synthetic fixture signature";
    let originals = || VerificationOriginals {
        payload: &release_bytes,
        payload_digest: Sha256Digest::hash_content(&release_bytes),
        material: BTreeMap::from([
            (
                Sha256Digest::hash_content(signature),
                VerificationMaterial {
                    role: VerificationMaterialRole::Signature,
                    bytes: signature,
                },
            ),
            (
                roots_digest,
                VerificationMaterial {
                    role: VerificationMaterialRole::TrustRoots,
                    bytes: roots,
                },
            ),
            (
                revocation_digest,
                VerificationMaterial {
                    role: VerificationMaterialRole::Revocation,
                    bytes: &revocation,
                },
            ),
        ]),
    };
    let coordinates = VerificationCoordinates {
        preparation: &prepared,
        identities: &identities,
        coordinate: &key,
        target: &target,
        binding: &binding,
    };
    let checked = VerificationRequest::for_release_record(
        originals(),
        coordinates,
        &policy,
        &release_subject,
    )?
    .with_signer_authorization(&grant)?;
    let rejected = [
        (
            &wrong_target,
            VerificationBinding {
                subject: unassigned,
                ..binding.clone()
            },
        ),
        (
            &target,
            VerificationBinding {
                subject: foreign_config,
                ..binding.clone()
            },
        ),
        (&wrong_target, binding.clone()),
    ];
    for (target, rejected) in &rejected {
        assert!(matches!(
            VerificationRequest::new(
                originals(),
                VerificationCoordinates {
                    target,
                    binding: rejected,
                    ..coordinates
                },
                &policy
            ),
            Err(VerificationError::InvalidRequest)
        ));
    }
    adapter.result.replace(Some(AdapterVerification {
        request: checked.identity(),
        checks: VerificationDimension::ALL
            .into_iter()
            .map(|dimension| (dimension, VerificationCheck::Passed))
            .collect(),
        authenticated_signing_times: BTreeSet::from([time]),
        signer: Some(grant.signer.clone()),
        signer_identity_kind: Some(grant.identity_kind),
        issuer: Some(grant.issuer.clone()),
        signer_authorization: Some(grant.digest()?),
        builder: Some(policy.builder.clone()),
        builder_parameters: policy.builder_parameters.clone(),
        producer: Some(policy.producer.clone()),
        subject: Some(subject.clone()),
        grouped_subject: Some(grouped_digest),
        selection: Some(selection_digest),
        material: Some(
            checked
                .originals()
                .material
                .iter()
                .map(|(digest, material)| (*digest, material.role))
                .collect(),
        ),
        effective_trust: Some(TrustLevel::SignedCi),
        source_content: None,
    }));
    let report = verify_protected_input(&checked, &adapter, time)?;
    assert_eq!(
        report.effective_trust(),
        Some(TrustLevel::SignedCi),
        "{:?}",
        report.assessment()
    );

    let target_occurrence = OccurrenceId::new("exact_depender")?;
    let candidate_context = ExpectedSubjectContext::new([
        (occurrence, provider_axis.clone()),
        (
            target_occurrence.clone(),
            ExpectedSubjectAxis {
                configuration: ExpectedSubjectConfiguration::Target(configuration),
                ..provider_axis
            },
        ),
    ])?;
    let subjects_bytes = manifest_bytes(vec![
        entry(
            target_occurrence.as_str(),
            "target_configuration_digest",
            configuration.to_string(),
        ),
        provider_entry,
    ])?;
    let subjects = CheckedSubjectManifestV2::from_bytes(&subjects_bytes)?;
    let repository = root.canonicalize()?;
    let location = || StoreLocation::Development {
        repository: &repository,
    };
    let store = initialize_store_roots(location())?;
    let install = |bytes: &[u8]| -> Result<_, Box<dyn Error>> {
        let mut file = tempfile::tempfile()?;
        file.write_all(bytes)?;
        let staged = stage_evidence_object(
            &store,
            &file,
            NonZeroUsize::new(bytes.len()).ok_or("fixture bytes")?,
        )?;
        Ok(install_staged_evidence_object(&staged)?)
    };
    let subjects_original = install(&subjects_bytes)?;
    let release_original = install(&release_bytes)?;
    let subjects_expected = || SupportingRecordExpectation::SubjectManifest {
        digest: subjects.digest(),
        context: &candidate_context,
        mode: SubjectMatchMode::Completeness,
    };
    let release_expected = || SupportingRecordExpectation::Release {
        subject: &release_subject,
        digest: release_digest,
    };
    let mut writer = StoreEvidenceIndex::open(&store)?;
    assert!(writer.commit_supporting_original(&subjects_original, &subjects_expected())?);
    assert!(writer.commit_supporting_original(&release_original, &release_expected())?);
    let receipt = writer.commit_checked_verification(&checked, &report)?;
    drop(writer);
    let read_only = open_read_only_store(location())?.ok_or("fixture read-only store")?;
    let mut reader = ReadOnlyEvidenceIndex::open(&read_only)?.ok_or("fixture read-only index")?;
    let supporting = [FrozenSupportingInput {
        raw: release_original.digest(),
        expected: release_expected(),
    }];
    let verification = [FrozenVerificationInput::for_checked_request(
        receipt, &checked,
    )?];
    let comparisons = BTreeMap::new();
    let required = BTreeMap::from([(key.clone(), BTreeSet::from([binding.clone()]))]);
    let references = NonZeroUsize::new(32).ok_or("fixture reference budget")?;
    let bytes = NonZeroUsize::new(128 * 1024).ok_or("fixture byte budget")?;
    let freeze_request = || FreezeEvaluationRequest {
        identities: &identities,
        evaluator: prepared.evaluator_receipt(),
        campaigns: &[],
        comparisons: &comparisons,
        subjects: FrozenSupportingInput {
            raw: subjects_original.digest(),
            expected: subjects_expected(),
        },
        supporting: &supporting,
        verification: &verification,
        required_verification: &required,
        evaluated_at: time,
        references,
        bytes,
    };
    let frozen = reader.freeze_evaluation_inputs(freeze_request())?;
    for (_, rejected) in rejected.into_iter().take(2) {
        let required = BTreeMap::from([(key.clone(), BTreeSet::from([rejected]))]);
        assert!(matches!(
            reader.freeze_evaluation_inputs(FreezeEvaluationRequest {
                required_verification: &required,
                ..freeze_request()
            }),
            Err(FreezeEvaluationError::ForeignContext)
        ));
    }
    assert_eq!(frozen.verification()[0].binding(), &binding);
    assert_eq!(frozen.verification()[0].receipt().digest(), receipt);
    let facets = identities
        .universe()
        .coordinates()
        .iter()
        .cloned()
        .map(|coordinate| (coordinate, None))
        .collect();
    let reports = [(&checked, &report)];
    let input = prepare_frozen_release_participant_inputs(
        &frozen,
        facets,
        policy.digest()?,
        FrozenVerificationReports {
            reports: &reports,
            future_skew: None,
        },
        &subject,
    )?;
    let result = eqm_application::evaluation::evaluate_frozen_participant_conformance(input)?;
    assert_eq!(
        result.unavailable_verification()[&key],
        BTreeSet::from([binding])
    );
    Ok(())
}

fn request(origin: AuthorityOrigin, region: &str) -> Result<PolicyProfileRequest, Box<dyn Error>> {
    Ok(PolicyProfileRequest::new(
        origin,
        PolicyRef::new(PolicyId::new("consumer.critical_flow")?, Revision::new(1)?),
        vec![ProfileRequest::new(
            ProfileId::new("audience.default")?,
            Revision::new(1)?,
            vec![(
                DimensionId::new("region")?,
                Some(SymbolicValueId::new(region)?),
            )],
        )?],
    )?)
}

#[test]
fn development_default_selection_is_explicit_and_derives_obligations() -> Result<(), Box<dyn Error>>
{
    let repository = example()?;
    let session = prepare(
        &SessionRequest::new(None, evaluation_time()?),
        repository.path(),
    )?;
    let default = request(AuthorityOrigin::CandidateLocal, "us")?;
    let prepared = prepare_obligations(
        session.finalized(),
        EvaluationMode::Development,
        None,
        Some(&default),
        None,
    )?;
    assert!(
        prepared
            .selection()
            .profiles()
            .contains_key(&ProfileId::new("audience.default")?)
    );
    assert!(
        !prepared.derivation().obligations.is_empty(),
        "development derivation must enumerate obligations"
    );
    Ok(())
}

#[test]
fn protected_modes_never_take_the_development_branch() -> Result<(), Box<dyn Error>> {
    let repository = example()?;
    let session = prepare(
        &SessionRequest::new(None, evaluation_time()?),
        repository.path(),
    )?;
    let default = request(AuthorityOrigin::CandidateLocal, "us")?;
    for mode in [EvaluationMode::PullRequest, EvaluationMode::Release] {
        let error = prepare_obligations(session.finalized(), mode, None, Some(&default), None);
        assert!(
            matches!(
                error,
                Err(ObligationPreparationError::Selection(
                    SelectionError::ExplicitSelectionRequired
                ))
            ),
            "protected mode {mode:?} must require an explicit selection"
        );
    }
    Ok(())
}

#[test]
fn protected_modes_reject_candidate_local_authority() -> Result<(), Box<dyn Error>> {
    let repository = example()?;
    let session = prepare(
        &SessionRequest::new(None, evaluation_time()?),
        repository.path(),
    )?;
    let candidate = request(AuthorityOrigin::CandidateLocal, "eu")?;
    let error = prepare_obligations(
        session.finalized(),
        EvaluationMode::Release,
        Some(&candidate),
        None,
        None,
    );
    assert!(
        matches!(
            error,
            Err(ObligationPreparationError::Selection(
                SelectionError::UntrustedSelection
            ))
        ),
        "release mode must reject candidate-local authority"
    );
    Ok(())
}

#[test]
fn trusted_invocation_selection_is_reusable_across_modes() -> Result<(), Box<dyn Error>> {
    let repository = example()?;
    let session = prepare(
        &SessionRequest::new(None, evaluation_time()?),
        repository.path(),
    )?;
    let trusted = request(AuthorityOrigin::TrustedInvocation, "eu")?;
    let pull_request = prepare_obligations(
        session.finalized(),
        EvaluationMode::PullRequest,
        Some(&trusted),
        None,
        None,
    )?;
    assert!(!pull_request.derivation().obligations.is_empty());
    let release = prepare_obligations(
        session.finalized(),
        EvaluationMode::Release,
        Some(&trusted),
        None,
        None,
    );
    assert!(
        matches!(
            release,
            Err(ObligationPreparationError::Selection(
                SelectionError::UntrustedSelection
            ))
        ),
        "release mode requires protected baseline authority"
    );
    Ok(())
}

fn typed(
    policy: Option<PolicyReference>,
    profiles: Vec<ProfileSelection>,
) -> PolicySelectionRequest {
    PolicySelectionRequest::development(policy, profiles)
}

#[test]
fn typed_request_resolves_the_same_exact_authority_as_the_adapter() -> Result<(), Box<dyn Error>> {
    let repository = example()?;
    let session = prepare(
        &SessionRequest::new(None, evaluation_time()?),
        repository.path(),
    )?;
    let input = typed(
        Some(PolicyReference::new(
            PolicyId::new("consumer.critical_flow")?,
            None,
        )),
        vec![ProfileSelection::new(
            ProfileId::new("audience.default")?,
            None,
            vec![(
                DimensionId::new("region")?,
                Some(SymbolicValueId::new("us")?),
            )],
        )],
    );
    let resolved =
        resolve_selection_request(session.finalized(), EvaluationMode::Development, &input)?;
    let expected = request(AuthorityOrigin::CandidateLocal, "us")?;
    assert_eq!(resolved, expected);
    let prepared = prepare_obligations(
        session.finalized(),
        EvaluationMode::Development,
        Some(&resolved),
        None,
        None,
    )?;
    assert!(!prepared.derivation().obligations.is_empty());
    Ok(())
}

#[test]
fn duplicate_identical_profile_selection_rejects_before_resolution() -> Result<(), Box<dyn Error>> {
    let repository = example()?;
    let session = prepare(
        &SessionRequest::new(None, evaluation_time()?),
        repository.path(),
    )?;
    let selection = ProfileSelection::new(ProfileId::new("audience.default")?, None, vec![]);
    let input = PolicySelectionRequest::development(None, vec![selection.clone(), selection]);
    assert!(matches!(
        resolve_selection_request(session.finalized(), EvaluationMode::Development, &input),
        Err(SelectionPreparationError::DuplicateProfile { .. })
    ));
    Ok(())
}

#[test]
fn missing_and_ambiguous_exact_revisions_reject() -> Result<(), Box<dyn Error>> {
    let repository = example()?;
    let policy_path = repository
        .path()
        .join("eqm/policies/consumer.critical_flow.toml");
    let policy = fs::read_to_string(&policy_path)?;
    fs::write(
        repository
            .path()
            .join("eqm/policies/consumer.critical_flow.r2.toml"),
        policy.replace("revision = 1", "revision = 2"),
    )?;
    let profile_path = repository.path().join("eqm/profiles/audience.default.toml");
    let profile = fs::read_to_string(&profile_path)?;
    fs::write(
        repository
            .path()
            .join("eqm/profiles/audience.default.r2.toml"),
        profile.replace("revision = 1", "revision = 2"),
    )?;
    let session = prepare(
        &SessionRequest::new(None, evaluation_time()?),
        repository.path(),
    )?;
    // An omitted revision with more than one stored revision is ambiguous.
    assert!(matches!(
        resolve_selection_request(
            session.finalized(),
            EvaluationMode::Development,
            &typed(
                Some(PolicyReference::new(
                    PolicyId::new("consumer.critical_flow")?,
                    None
                )),
                vec![]
            )
        ),
        Err(SelectionPreparationError::PolicyAmbiguous { .. })
    ));
    // An explicit revision that is not stored is missing, never remapped.
    assert!(matches!(
        resolve_selection_request(
            session.finalized(),
            EvaluationMode::Development,
            &typed(
                Some(PolicyReference::new(
                    PolicyId::new("consumer.critical_flow")?,
                    Some(Revision::new(9)?)
                )),
                vec![]
            )
        ),
        Err(SelectionPreparationError::PolicyNotFound { .. })
    ));
    assert!(matches!(
        resolve_selection_request(
            session.finalized(),
            EvaluationMode::Development,
            &typed(
                Some(PolicyReference::new(
                    PolicyId::new("consumer.critical_flow")?,
                    Some(Revision::new(1)?)
                )),
                vec![ProfileSelection::new(
                    ProfileId::new("audience.default")?,
                    Some(Revision::new(9)?),
                    vec![],
                )]
            )
        ),
        Err(SelectionPreparationError::ProfileNotFound { .. })
    ));
    Ok(())
}
