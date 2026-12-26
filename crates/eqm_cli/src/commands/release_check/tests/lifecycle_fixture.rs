use super::snapshot_fixture::{SnapshotFixture, SnapshotPhase};
use super::{
    SyntheticReleaseAuthority, checked_release_authority_with_runtime, configured_baseline,
    each_target_only, evaluation, release_fixture_with, release_invocation, rewrite_contract,
    seal_field,
};
use crate::session::{PreparedSession, SessionRequest, prepare};
use eqm_application::authority::ProtectedEvaluatorReceipt;
use eqm_application::evaluation::{
    CurrentAcceptanceReason, CurrentAcceptanceStatus, FrozenVerificationReports,
    evaluate_current_release_phase_acceptance,
};
use eqm_application::release::{
    CandidateReadiness, IssuedReleaseAuthorization, PreparedReleaseAuthorization,
    PreparedReleaseEvaluation, ReleaseAuthorizationIssueError, ReleaseEvaluation,
    ReleaseEvaluationError, ReleaseExposureReason, ReleasePredecessor, ReleaseSnapshotInputs,
    consume_release_authorization, issue_release_authorization, prepare_release_authorization,
    prepare_release_evaluation,
};
use eqm_application::storage::sqlite::{
    ArchivedDecision, FreezeEvaluationError, FreezeEvaluationRequest, ReadOnlyEvidenceIndex,
    SupportingRecordError, SupportingRecordExpectation,
};
use eqm_application::{
    AuthorityRequest, PreparedObligationIdentities, PreparedObligations, ProtectedPreparationError,
    authority::{AuthorityError, BaselineMaterial},
    prepare_expected_selections, prepare_obligation_identities,
};
use eqm_domain::{RawObjectDigest, ReleaseLifecycleTimeError, Sha256Digest, UtcInstant};
use eqm_engine::{
    EvaluationMode, ReleaseCheck, VerificationDimension, VerificationObject, VerificationReason,
};
use eqm_protocol::{
    CanonicalInstant, CheckedReleaseEvaluationContextV2, FactValueDto,
    RELEASE_EVALUATION_CONTEXT_SCHEMA_V2, ReleaseEvaluationContextV2Dto,
    ReleaseEvaluationPhaseV2Dto, ReleaseRecordDto,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;

mod authorization_cohort;
mod authorization_fixture;
mod conditional_authorization_fixture;
mod deployment_consumption_fixture;
mod transformation_fixture;

fn session_at(root: &Path, now: UtcInstant) -> Result<PreparedSession, Box<dyn Error>> {
    let invocation = release_invocation("pass")?;
    Ok(prepare(
        &SessionRequest::at(invocation.global, invocation.command.name, now),
        root,
    )?)
}

fn context_at(
    record: &ReleaseEvaluationContextV2Dto,
    now: UtcInstant,
    phase: ReleaseEvaluationPhaseV2Dto,
) -> Result<CheckedReleaseEvaluationContextV2, Box<dyn Error>> {
    let record = ReleaseEvaluationContextV2Dto {
        evaluated_at: CanonicalInstant::new(now.to_string().parse()?),
        phase,
        ..record.clone()
    };
    Ok(CheckedReleaseEvaluationContextV2::from_bytes(
        &serde_json::to_vec(&record)?,
    )?)
}

fn pin_authority(
    authority: &mut SyntheticReleaseAuthority,
    context: &CheckedReleaseEvaluationContextV2,
) -> Result<(), Box<dyn Error>> {
    let pin = context.digest().as_digest();
    authority.configuration = configured_baseline::configuration_with_pins(
        AuthorityRequest::new(EvaluationMode::Release),
        &BaselineMaterial {
            graph: &authority.graph,
            scope_bindings: &authority.scope_bindings,
            selection: authority.selection.clone(),
            expected_selections: authority.selections.clone(),
        },
        configured_baseline::evaluator_identity()?,
        authority
            .snapshot
            .as_ref()
            .ok_or("release template")?
            .trust_configuration()?,
    )?
    .with_release_phase(pin)?;
    Ok(())
}

fn context_only_authority(
    phase: &SyntheticReleaseAuthority,
    trust: eqm_domain::TrustConfigurationDigest,
) -> Result<SyntheticReleaseAuthority, Box<dyn Error>> {
    let configuration = configured_baseline::configuration_with_pins(
        AuthorityRequest::new(EvaluationMode::Release),
        &BaselineMaterial {
            graph: &phase.graph,
            scope_bindings: &phase.scope_bindings,
            selection: phase.selection.clone(),
            expected_selections: phase.selections.clone(),
        },
        configured_baseline::evaluator_identity()?,
        trust,
    )?;
    Ok(SyntheticReleaseAuthority {
        graph: phase.graph.clone(),
        scope_bindings: phase.scope_bindings.clone(),
        selection: phase.selection.clone(),
        configuration,
        evaluator_override: None,
        verifier: phase.verifier.clone(),
        selections: phase.selections.clone(),
        snapshot: None,
        additional_required: BTreeSet::new(),
    })
}

type PhaseInputs<'a> = (
    PreparedReleaseEvaluation<'a>,
    PreparedObligations<'a>,
    PreparedObligationIdentities,
);

fn phase_inputs<'a>(
    session: &'a PreparedSession,
    context: &'a CheckedReleaseEvaluationContextV2,
    authority: &'a SyntheticReleaseAuthority,
) -> Result<PhaseInputs<'a>, Box<dyn Error>> {
    let phase = prepare_release_evaluation(session, context)?;
    let claims = evaluation::release_selection_request(
        Some("consumer.critical_flow@1"),
        &["audience.default@1=region:us".to_owned()],
        &[],
    )?;
    let prepared = phase.prepare_authority(&claims, Some(authority))?;
    let frozen = prepare_expected_selections(session.finalized(), &prepared, None)?;
    let identities = prepare_obligation_identities(session.finalized(), &frozen)?;
    Ok((phase, prepared, identities))
}

#[test]
fn application_release_phases_bind_readiness_and_verified_deployment() -> Result<(), Box<dyn Error>>
{
    let readiness_at: UtcInstant = "2026-08-08T00:00:02Z".parse()?;
    let deployment_at: UtcInstant = "2026-08-08T00:00:04Z".parse()?;
    let evaluated_at: UtcInstant = "2026-08-08T00:00:06Z".parse()?;
    let repository = release_fixture_with("pass", false, "signed_ci", |root| {
        each_target_only(root)?;
        rewrite_contract(
            root,
            "eqm/policies/release.toml",
            "required_targets = [\"android\", \"ios\", \"web\"]",
            "required_targets = [\"web\"]",
        )
    })?;
    let root = repository.path();
    let receipt_path = root.join(".eqm/releases/pass.generated.json");
    let mut receipt: Value = serde_json::from_slice(&fs::read(&receipt_path)?)?;
    receipt["released_at"] = json!(deployment_at.to_string());
    receipt
        .as_object_mut()
        .ok_or("release receipt")?
        .remove("record_digest");
    seal_field(&mut receipt, "record_digest")?;
    fs::write(&receipt_path, serde_json::to_vec(&receipt)?)?;
    let mut authority =
        checked_release_authority_with_runtime(root, evaluated_at, None, |runtime| {
            runtime.observed_at = "2026-08-08T00:00:05Z".to_owned();
            runtime.expires_at = "2026-08-08T00:00:07Z".to_owned();
            for fact in &mut runtime.facts {
                if fact.surface == "account.create.signup.identifier" && fact.key == "/signup" {
                    fact.value = FactValueDto::Boolean(false);
                }
            }
        })?;
    authority.enable_lifecycle_test_signatures()?;
    let observed_release_bytes = fs::read(&receipt_path)?;
    let (_, observed_release) = ReleaseRecordDto::decode(&observed_release_bytes)?;
    let observed_release_raw = RawObjectDigest::hash_content(&observed_release_bytes);
    // Keep the prepared template in memory. Readiness opens a fresh store and
    // has neither a retained deployment original nor the CLI ingress files.
    let parked = tempfile::tempdir()?;
    for name in ["store", "releases", "runtime-facts"] {
        fs::rename(root.join(".eqm").join(name), parked.path().join(name))?;
    }
    let template = authority.snapshot.as_ref().ok_or("release template")?;
    let ready_session = session_at(root, readiness_at)?;
    let configuration = eqm_application::prepare_target_configuration(
        &ready_session,
        &eqm_domain::TargetId::new("web")?,
    )?
    .digest();
    let ready_record = ReleaseEvaluationContextV2Dto {
        schema: RELEASE_EVALUATION_CONTEXT_SCHEMA_V2.to_string(),
        candidate_manifest_digest: template.phase_manifest_digest(configuration)?.to_string(),
        target: "web".to_owned(),
        evaluated_at: CanonicalInstant::new(readiness_at.to_string().parse()?),
        phase: ReleaseEvaluationPhaseV2Dto::CandidateReadiness {},
    };
    let ready_context =
        CheckedReleaseEvaluationContextV2::from_bytes(&serde_json::to_vec(&ready_record)?)?;
    let wrong_instant_session = session_at(root, deployment_at)?;
    assert!(matches!(
        prepare_release_evaluation(&wrong_instant_session, &ready_context),
        Err(ReleaseEvaluationError::Context)
    ));
    pin_authority(&mut authority, &ready_context)?;
    let (phase, prepared, identities) = phase_inputs(&ready_session, &ready_context, &authority)?;
    assert_eq!(
        prepared.universe().policy().required_targets(),
        &BTreeSet::from([ready_context.target().clone()])
    );
    let template = authority.snapshot.as_ref().ok_or("release template")?;
    let verifier = authority.verifier.as_deref().ok_or("synthetic verifier")?;
    let ready_fixture = template.seed_phase_from(
        &ready_session,
        &prepared,
        &identities,
        verifier,
        SnapshotPhase::Readiness,
        readiness_at,
    )?;
    let Some(ReleaseEvaluation::CandidateReadiness(readiness)) = ready_fixture
        .with_inputs(
            &prepared,
            &identities,
            verifier,
            &BTreeSet::new(),
            &[],
            |inputs| phase.evaluate(&prepared, inputs, ReleasePredecessor::None),
        )
        .map_err(|error| format!("readiness evaluation: {error}"))?
    else {
        return Err("expected candidate readiness without deployment inputs".into());
    };
    let ready: Value = serde_json::from_slice(readiness.decision().bytes())?;
    assert_eq!(
        ready["scope"]["release_context"],
        ready_context.digest().to_string()
    );
    assert_eq!(ready["inputs"]["supporting"], json!([]));
    assert!(
        ready["inputs"]["evidence"]
            .as_array()
            .is_some_and(|values| !values.is_empty())
    );
    assert!(
        ready["outcome"]["facets"]
            .as_array()
            .is_some_and(|facets| { facets.iter().any(|facet| facet["status"] == "satisfied") }),
        "readiness must evaluate a checked normal facet: {ready}"
    );
    let historical_evaluator = prepared
        .evaluator_receipt()
        .ok_or("readiness evaluator")?
        .clone();
    let authorization_inputs = authorization_fixture::assert_protected_authorization(
        &readiness,
        &ready_context,
        &ready_fixture,
        &historical_evaluator,
        authority.configuration.baseline().policy_selection,
    )?;
    let authorization = prepare_release_authorization(
        &authorization_inputs.request,
        &readiness,
        &historical_evaluator,
        authorization_inputs.issue_pin,
    )?;
    let pinned_record = prepare_release_authorization(
        &authorization_inputs.request,
        &readiness,
        &historical_evaluator,
        authorization_inputs.retained_record_pin,
    )?;
    let ready_archive = ready_fixture.assert_phase_replay(
        &ready_session,
        &prepared,
        &identities,
        verifier,
        &[],
        readiness.decision(),
    )?;
    assert_archived_attestation(&ready_session, &ready_archive)?;
    assert_signed_archive(&ready_session, &ready_archive)?;

    let [receipt, runtime] = template
        .supporting(SnapshotPhase::Legacy)
        .try_into()
        .map_err(|_| "two retained deployment originals")?;
    let SupportingRecordExpectation::Release { digest, .. } = receipt.expected else {
        return Err("deployment record digest".into());
    };
    assert_eq!(receipt.raw, observed_release_raw);
    assert_eq!(digest, observed_release.record_digest());
    let deployed_phase = ReleaseEvaluationPhaseV2Dto::DeployedConformance {
        readiness_context_digest: ready_context.digest().to_string(),
        readiness_decision_digest: readiness.decision().digest().to_string(),
        deployment_record_digest: digest.to_string(),
        deployment_receipt_digest: receipt.raw.to_string(),
        runtime_facts_digest: runtime.raw.to_string(),
    };
    let issued_authorization = verify_current_readiness(
        &mut authority,
        root,
        &ready_record,
        readiness_at,
        &ready_archive,
        (&authorization, &pinned_record),
        &historical_evaluator,
    )?;
    let (promotion_permission, consumption) =
        deployment_consumption_fixture::assert_promotion_consumption(
            &issued_authorization,
            &observed_release,
            observed_release_raw,
            &historical_evaluator,
            authority.configuration.baseline().policy_selection,
        )?;
    transformation_fixture::assert_transformed_promotion(&issued_authorization, &observed_release)?;
    // Preserve the readiness originals and evaluate the deployed evidence in a
    // fresh capture. The phase-specific evidence has a different material binding.
    fs::rename(
        root.join(".eqm/store"),
        parked.path().join("readiness-store"),
    )?;
    let deployed_context = context_at(&ready_record, evaluated_at, deployed_phase.clone())?;
    pin_authority(&mut authority, &deployed_context)?;
    let deployed_session = session_at(root, evaluated_at)?;
    let (phase, prepared, identities) =
        phase_inputs(&deployed_session, &deployed_context, &authority)?;
    let template = authority.snapshot.as_ref().ok_or("release template")?;
    let verifier = authority.verifier.as_deref().ok_or("synthetic verifier")?;
    let deployed = SnapshotPhase::Deployed(&deployed_context);
    let mut deployed_fixture = template.seed_phase_from(
        &deployed_session,
        &prepared,
        &identities,
        verifier,
        deployed,
        evaluated_at,
    )?;
    let supporting = deployed_fixture.supporting(deployed);
    let result = deployed_fixture
        .with_inputs(
            &prepared,
            &identities,
            verifier,
            &BTreeSet::new(),
            &supporting,
            |inputs| {
                phase.evaluate_consumed_deployment(&prepared, inputs, &readiness, &consumption)
            },
        )
        .map_err(|error| format!("deployed evaluation: {error}"))?
        .ok_or("expected a consumed deployment decision")?;
    assert_eq!(result.receipt().digest(), consumption.receipt().digest());
    let result = result.conformance();
    let recorded: Value = serde_json::from_slice(result.decision().bytes())?;
    assert_ne!(result.decision().digest(), readiness.decision().digest());
    assert_eq!(
        recorded["scope"]["release_context"],
        deployed_context.digest().to_string()
    );
    assert_eq!(recorded["inputs"]["subjects"], ready["inputs"]["subjects"]);
    assert!(
        recorded["outcome"]["facets"]
            .as_array()
            .is_some_and(|facets| { facets.iter().any(|facet| facet["status"] == "satisfied") }),
        "deployment must evaluate its record-bound evidence: {recorded}"
    );
    let raw = recorded["inputs"]["supporting"]
        .as_array()
        .ok_or("deployed originals")?;
    assert_eq!(raw.len(), 2);
    assert!(
        supporting
            .iter()
            .all(|input| raw.contains(&json!(input.raw.to_string())))
    );
    assert_eq!(result.exposure().status(), ReleaseCheck::Mismatch);
    assert!(result.exposure().runtime_matches_context());
    assert!(result.exposure().findings().iter().any(|finding| {
        finding.coordinate.as_ref().is_some_and(|coordinate| {
            coordinate.surface.as_str() == "account.create.signup.identifier"
        }) && finding.reason == ReleaseExposureReason::RequiredDisabled
    }));
    let benchmark_runtime = std::env::var_os("EQM_MEASURE_DEPLOYED_FIXTURE").is_some();
    let mut runtime_samples = Vec::new();
    if benchmark_runtime {
        for _ in 0..7 {
            let started = std::time::Instant::now();
            let measured = deployed_fixture
                .with_inputs(
                    &prepared,
                    &identities,
                    verifier,
                    &BTreeSet::new(),
                    &supporting,
                    |inputs| {
                        phase.evaluate_consumed_deployment(
                            &prepared,
                            inputs,
                            &readiness,
                            &consumption,
                        )
                    },
                )?
                .ok_or("timed deployment decision")?;
            runtime_samples.push(u64::try_from(started.elapsed().as_micros())?);
            let measured = measured.conformance();
            assert_eq!(measured.decision().digest(), result.decision().digest());
            assert_eq!(measured.exposure().status(), ReleaseCheck::Mismatch);
            assert!(measured.exposure().runtime_matches_context());
        }
    }
    let reencoded_original = serde_json::to_vec_pretty(&ReleaseRecordDto::from(&observed_release))?;
    let (_, reencoded_release) = ReleaseRecordDto::decode(&reencoded_original)?;
    assert_eq!(
        reencoded_release.record_digest(),
        observed_release.record_digest()
    );
    let reencoded_raw = RawObjectDigest::hash_content(&reencoded_original);
    assert_ne!(reencoded_raw, observed_release_raw);
    let alternate_observation =
        deployment_consumption_fixture::observed_promotion(&reencoded_release, reencoded_raw)?;
    let alternate_consumption =
        consume_release_authorization(&promotion_permission, &alternate_observation)?;
    let wrong_original = deployed_fixture.with_inputs(
        &prepared,
        &identities,
        verifier,
        &BTreeSet::new(),
        &supporting,
        |inputs| {
            phase.evaluate_consumed_deployment(
                &prepared,
                inputs,
                &readiness,
                &alternate_consumption,
            )
        },
    );
    assert!(
        matches!(wrong_original, Err(error) if error.downcast_ref() == Some(&ReleaseEvaluationError::Consumption))
    );
    let mut later_observation = deployment_consumption_fixture::observed_promotion(
        &observed_release,
        observed_release_raw,
    )?;
    later_observation.promoted_at = "2026-08-08T00:00:05Z".parse()?;
    let later_consumption =
        consume_release_authorization(&promotion_permission, &later_observation)?;
    assert_eq!(
        later_consumption
            .receipt()
            .receipt()
            .release_record_original,
        consumption.receipt().receipt().release_record_original
    );
    let mismatched_time = deployed_fixture.with_inputs(
        &prepared,
        &identities,
        verifier,
        &BTreeSet::new(),
        &supporting,
        |inputs| {
            phase.evaluate_consumed_deployment(&prepared, inputs, &readiness, &later_consumption)
        },
    );
    assert!(
        matches!(mismatched_time, Err(error) if error.downcast_ref() == Some(&ReleaseEvaluationError::Consumption))
    );
    let deployed_archive = deployed_fixture.assert_phase_replay(
        &deployed_session,
        &prepared,
        &identities,
        verifier,
        &supporting,
        result.decision(),
    )?;
    drop(supporting);
    let selected_receipts = deployed_fixture.receipts.clone();
    if benchmark_runtime {
        deployed_fixture
            .receipts
            .retain(|binding, _| !matches!(binding.object, VerificationObject::Runtime(_)));
        assert!(deployed_fixture.receipts.len() < selected_receipts.len());
        let unverified_supporting = deployed_fixture.supporting(deployed);
        let unverified_runtime = deployed_fixture
            .with_inputs(
                &prepared,
                &identities,
                verifier,
                &BTreeSet::new(),
                &unverified_supporting,
                |inputs| {
                    phase.evaluate_consumed_deployment(&prepared, inputs, &readiness, &consumption)
                },
            )?
            .ok_or("decision with unverified runtime input")?;
        let exposure = unverified_runtime.conformance().exposure();
        assert_eq!(exposure.status(), ReleaseCheck::Unknown);
        assert!(!exposure.runtime_matches_context());
        assert!(
            exposure
                .findings()
                .iter()
                .any(|finding| { finding.reason == ReleaseExposureReason::UnverifiedObservation })
        );
        drop(unverified_supporting);
        deployed_fixture.receipts = selected_receipts.clone();
        println!(
            "eqm_deployed_benchmark {}",
            json!({
                "verified_runtime_samples_us": runtime_samples,
                "decision_bytes": result.decision().bytes().len(),
                "supporting_originals": raw.len(),
                "verified_runtime_exposure": "mismatch",
                "unverified_runtime_exposure": "unknown",
            })
        );
    }
    deployed_fixture.receipts.retain(|binding, _| {
        binding.object != VerificationObject::Release(observed_release.record_digest())
    });
    assert!(deployed_fixture.receipts.len() < selected_receipts.len());
    let unverified_supporting = deployed_fixture.supporting(deployed);
    let unverified_release = deployed_fixture.with_inputs(
        &prepared,
        &identities,
        verifier,
        &BTreeSet::new(),
        &unverified_supporting,
        |inputs| phase.evaluate_consumed_deployment(&prepared, inputs, &readiness, &consumption),
    );
    deployed_fixture.receipts = selected_receipts;
    assert!(
        matches!(unverified_release, Err(error) if error.downcast_ref() == Some(&ReleaseEvaluationError::Consumption))
    );
    let original_report = assert_archived_attestation(&deployed_session, &deployed_archive)?;

    verify_rejections(
        &mut authority,
        &deployed_session,
        &deployed_fixture,
        &ready_record,
        &readiness,
        deployment_at,
        deployed_phase,
    )?;
    rewrite_contract(
        root,
        "eqm/policies/release.toml",
        "Fixture critical flow",
        "Later fixture policy title",
    )?;
    let later_session = session_at(root, "2026-08-09T12:00:00Z".parse()?)?;
    let later_report = assert_archived_attestation(&later_session, &deployed_archive)?;
    assert_ne!(
        later_report["workspace_digest"],
        original_report["workspace_digest"]
    );
    assert_eq!(
        later_report["result"]["statement"],
        original_report["result"]["statement"]
    );
    Ok(())
}

fn assert_archived_attestation(
    session: &PreparedSession,
    archive: &ArchivedDecision,
) -> Result<Value, Box<dyn Error>> {
    let decision = archive.reference().decision();
    let expected = eqm_application::attestation::attest_stored_decision(session, decision)?;
    let digest = decision.to_string();
    let crate::cli::ParseOutcome::Run(parsed) = crate::cli::parse([
        "attest",
        "--decision",
        digest.as_str(),
        "--offline",
        "--format",
        "json",
        "--no-progress",
    ])?
    else {
        return Err("unexpected help".into());
    };
    let execution = crate::commands::execute(parsed, session.repository_root())?;
    assert_eq!(execution.exit_code, 0);
    let report = execution.payload.json;
    assert_eq!(
        report["schema"],
        eqm_protocol::COMMAND_RESULT_SCHEMA_V2.to_string()
    );
    assert_eq!(report["command"], "attest");
    assert_eq!(report["context"]["offline"], true);
    assert_eq!(report["result"]["kind"], "attest");
    assert_eq!(report["result"]["signed"], false);
    assert!(report["result"]["signer"].is_null());
    let statement = &report["result"]["statement"];
    assert_eq!(statement["predicate"]["decision"], digest);
    assert_eq!(
        statement["predicate"]["evaluated_at"],
        archive.evaluated_at()?.to_string()
    );
    assert_eq!(statement, &serde_json::to_value(expected)?);
    Ok(report)
}

fn assert_signed_archive(
    session: &PreparedSession,
    archive: &ArchivedDecision,
) -> Result<(), Box<dyn Error>> {
    use eqm_application::trust::decision_signing::{
        AttestationSigningAuthority, DecisionSigner, DecisionSigningError,
    };
    use eqm_domain::SelectorText;
    use sigstore_verify::{
        crypto::{KeyPair, VerificationKey},
        types::{DsseEnvelope, SignatureBytes},
    };
    use std::cell::Cell;

    struct FixtureSigner<'a> {
        id: &'a SelectorText,
        key: &'a KeyPair,
        offline: bool,
        calls: Cell<usize>,
    }

    impl DecisionSigner for FixtureSigner<'_> {
        fn identifier(&self) -> &SelectorText {
            self.id
        }

        fn supports_offline(&self) -> bool {
            self.offline
        }

        fn sign(&self, bytes: &[u8]) -> Result<SignatureBytes, Box<dyn Error>> {
            self.calls.set(self.calls.get() + 1);
            Ok(self.key.sign(bytes)?)
        }
    }

    let cancellation = eqm_runner::CancellationToken::default();
    let decision = archive.reference().decision();
    let signer = SelectorText::new("fixture-local")?;
    let key = KeyPair::generate_ecdsa_p256()?;
    let public_key = key.public_key_der()?;
    let local = FixtureSigner {
        id: &signer,
        key: &key,
        offline: true,
        calls: Cell::new(0),
    };
    let network = FixtureSigner {
        id: &signer,
        key: &key,
        offline: false,
        calls: Cell::new(0),
    };
    let authority = AttestationSigningAuthority::new(
        signer.clone(),
        decision,
        VerificationKey::from_spki(&public_key)?,
        &local,
    );
    let online_only = AttestationSigningAuthority::new(
        signer.clone(),
        decision,
        VerificationKey::from_spki(&public_key)?,
        &network,
    );
    let execute = |parsed, root| {
        crate::commands::execute_cancellable_with_signer(
            parsed,
            root,
            &cancellation,
            Some(&authority),
        )
    };
    let selected = decision.to_string();
    let invocation = |decision: &str, signer: &str| -> Result<_, Box<dyn Error>> {
        let crate::cli::ParseOutcome::Run(parsed) = crate::cli::parse([
            "attest",
            "--decision",
            decision,
            "--signer",
            signer,
            "--offline",
            "--format",
            "json",
        ])?
        else {
            return Err("unexpected help".into());
        };
        Ok(parsed)
    };
    let missing = tempfile::tempdir()?.path().join("missing");
    let Err(error) = crate::commands::execute(invocation(&selected, signer.as_str())?, &missing)
    else {
        return Err("standalone signing obtained authority".into());
    };
    assert_eq!(
        error.to_string(),
        "no signer authority is configured for this workspace"
    );

    let different_decision = Sha256Digest::hash_content(b"different archived decision").to_string();
    for parsed in [
        invocation(&selected, "fixture-other")?,
        invocation(&different_decision, signer.as_str())?,
    ] {
        let Err(error) = execute(parsed, &missing) else {
            return Err("unapproved signing selection reached the workspace".into());
        };
        assert!(matches!(
            error.downcast_ref::<AuthorityError>(),
            Some(AuthorityError::Invalid)
        ));
    }
    let crate::cli::ParseOutcome::Run(parsed) =
        crate::cli::parse(["attest", "--signer", signer.as_str()])?
    else {
        return Err("unexpected help".into());
    };
    let Err(error) = execute(parsed, &missing) else {
        return Err("signing without an exact decision was accepted".into());
    };
    assert_eq!(error.to_string(), "--signer requires --decision");

    let Err(error) = crate::commands::execute_cancellable_with_signer(
        invocation(&selected, signer.as_str())?,
        session.repository_root(),
        &cancellation,
        Some(&online_only),
    ) else {
        return Err("offline signing used a provider without offline capability".into());
    };
    assert!(matches!(
        error.downcast_ref::<DecisionSigningError>(),
        Some(DecisionSigningError::OfflineUnsupported)
    ));
    assert_eq!(network.calls.get(), 0);
    assert_eq!(local.calls.get(), 0);
    let failure =
        crate::failure::execution_failure(crate::cli::CommandName::Attest, error.as_ref());
    assert_eq!(
        failure.error.code,
        eqm_protocol::CommandFailureCode::UnavailableCapability
    );
    assert_eq!(failure.error.exit_code, 7);

    let cancelled = eqm_runner::CancellationToken::default();
    cancelled.cancel();
    let Err(error) = crate::commands::execute_cancellable_with_signer(
        invocation(&selected, signer.as_str())?,
        session.repository_root(),
        &cancelled,
        Some(&authority),
    ) else {
        return Err("pre-cancelled signing produced a result".into());
    };
    assert!(matches!(
        error.downcast_ref::<DecisionSigningError>(),
        Some(DecisionSigningError::Cancelled)
    ));
    let failure =
        crate::failure::execution_failure(crate::cli::CommandName::Attest, error.as_ref());
    assert_eq!(
        failure.error.code,
        eqm_protocol::CommandFailureCode::Cancelled
    );
    assert_eq!(failure.error.exit_code, 130);
    assert_eq!(local.calls.get(), 0);

    let execution = execute(
        invocation(&selected, signer.as_str())?,
        session.repository_root(),
    )?;
    assert_eq!(execution.exit_code, 0);
    let report = execution.payload.json;
    assert_eq!(
        report["schema"],
        eqm_protocol::COMMAND_RESULT_SCHEMA_V2.to_string()
    );
    assert_eq!(report["result"]["kind"], "attest");
    assert_eq!(report["result"]["signed"], true);
    assert_eq!(report["result"]["signer"], signer.as_str());
    assert_eq!(report["context"]["offline"], true);
    let validator = jsonschema::draft202012::new(&eqm_protocol::command_result_schema_v2()?)?;
    assert!(
        validator.is_valid(&report),
        "signed command result did not match the public schema"
    );
    let envelope: eqm_protocol::DsseEnvelopeDto =
        serde_json::from_value(report["result"]["statement"].clone())?;
    assert_eq!(envelope.payload_type, eqm_protocol::DSSE_PAYLOAD_TYPE);
    assert_eq!(envelope.signatures.len(), 1);
    let expected = eqm_application::attestation::attest_archive(archive)?;
    let expected = eqm_protocol::canonical_member_bytes(&expected)?;
    let verified: DsseEnvelope = serde_json::from_value(serde_json::to_value(envelope)?)?;
    let verification_key = VerificationKey::from_spki(&public_key)?;
    let verify = |envelope: &DsseEnvelope| -> Result<(), Box<dyn Error>> {
        assert_eq!(envelope.payload.as_bytes(), expected.as_slice());
        assert_eq!(envelope.signature.keyid.as_str(), signer.as_str());
        verification_key.verify(envelope.pae(), &envelope.signature.sig)?;
        Ok(())
    };
    verify(&verified)?;
    assert_eq!(local.calls.get(), 1);

    let crate::cli::ParseOutcome::Run(parsed) = crate::cli::parse([
        "attest",
        "--decision",
        selected.as_str(),
        "--signer",
        signer.as_str(),
        "--offline",
    ])?
    else {
        return Err("unexpected help".into());
    };
    let format = parsed.global.format;
    assert_eq!(format, crate::cli::OutputFormat::Human);
    let execution = execute(parsed, session.repository_root())?;
    assert_eq!(execution.exit_code, 0);
    let document = crate::renderer::render(&execution.payload, format)?;
    let mut stdout = Vec::new();
    crate::renderer::deliver(&document, None, &mut stdout)?;
    let statement: Value = serde_json::from_slice(&stdout)?;
    assert_eq!(statement, execution.payload.json["result"]["statement"]);
    assert_eq!(
        stdout.as_slice(),
        format!("{}\n", serde_json::to_string(&statement)?).as_bytes()
    );
    let delivered: DsseEnvelope = serde_json::from_value(statement)?;
    verify(&delivered)?;

    let destination = tempfile::tempdir()?;
    let path = destination.path().join("decision.dsse.json");
    let output = crate::renderer::prepare_explicit_output(&path)?;
    let mut unused_stdout = Vec::new();
    crate::renderer::deliver(&document, Some(&output), &mut unused_stdout)?;
    assert!(unused_stdout.is_empty());
    assert_eq!(fs::read(path)?, stdout);
    assert_eq!(local.calls.get(), 2);
    Ok(())
}

fn verify_current_readiness(
    authority: &mut SyntheticReleaseAuthority,
    root: &Path,
    record: &ReleaseEvaluationContextV2Dto,
    readiness_at: UtcInstant,
    archive: &ArchivedDecision,
    (authorization, pinned_record): (
        &PreparedReleaseAuthorization<'_>,
        &PreparedReleaseAuthorization<'_>,
    ),
    historical_evaluator: &ProtectedEvaluatorReceipt,
) -> Result<IssuedReleaseAuthorization, Box<dyn Error>> {
    let mut issued_authorization = None;
    for (time, status, evidence_phase) in [
        (
            "2026-08-08T00:00:03Z",
            CurrentAcceptanceStatus::Acceptable,
            SnapshotPhase::Readiness,
        ),
        (
            "2026-08-08T00:00:03Z",
            CurrentAcceptanceStatus::Unacceptable,
            SnapshotPhase::TamperedReadiness,
        ),
        (
            "2026-08-09T00:00:03Z",
            CurrentAcceptanceStatus::Unacceptable,
            SnapshotPhase::Readiness,
        ),
    ] {
        let now = time.parse()?;
        let session = session_at(root, now)?;
        let context = context_at(
            record,
            now,
            ReleaseEvaluationPhaseV2Dto::CandidateReadiness {},
        )?;
        pin_authority(authority, &context)?;
        let (phase, prepared, identities) = phase_inputs(&session, &context, authority)?;
        let template = authority.snapshot.as_ref().ok_or("release template")?;
        let verifier = authority.verifier.as_deref().ok_or("synthetic verifier")?;
        let fixture = template.seed_phase_from(
            &session,
            &prepared,
            &identities,
            verifier,
            evidence_phase,
            readiness_at,
        )?;
        let current = fixture
            .with_inputs(
                &prepared,
                &identities,
                verifier,
                &BTreeSet::new(),
                &[],
                |inputs| phase.evaluate(&prepared, inputs, ReleasePredecessor::None),
            )?
            .ok_or("exact current readiness decision")?;
        let evaluator = prepared.evaluator_receipt().ok_or("current evaluator")?;
        let result = evaluate_current_release_phase_acceptance(archive, &current, now, evaluator)?;
        assert_eq!(result.decision(), archive.reference().decision());
        assert_ne!(result.current_evaluation(), result.decision());
        assert_eq!(result.status(), status, "{time}: {:?}", result.reasons());
        if matches!(evidence_phase, SnapshotPhase::TamperedReadiness) {
            assert!(result.reasons().iter().any(|reason| matches!(
                reason,
                CurrentAcceptanceReason::Verification(
                    VerificationObject::Evidence(_),
                    VerificationReason::RejectedDimension(VerificationDimension::Signature),
                )
            )));
            for unrelated in [
                CurrentAcceptanceReason::ExpiredDecision,
                CurrentAcceptanceReason::CurrentTimeMismatch,
                CurrentAcceptanceReason::ScopeChanged,
                CurrentAcceptanceReason::TrustChanged,
            ] {
                assert!(!result.reasons().contains(&unrelated), "{unrelated:?}");
            }
            assert!(matches!(
                issue_release_authorization(authorization, archive, &current, now, evaluator),
                Err(ReleaseAuthorizationIssueError::CurrentAcceptance)
            ));
            continue;
        }
        assert_eq!(
            result
                .reasons()
                .contains(&CurrentAcceptanceReason::ExpiredDecision),
            status == CurrentAcceptanceStatus::Unacceptable
        );
        assert!(
            !result
                .reasons()
                .contains(&CurrentAcceptanceReason::InputsChanged)
        );
        assert!(
            !result
                .reasons()
                .contains(&CurrentAcceptanceReason::ScopeChanged)
        );
        if status == CurrentAcceptanceStatus::Acceptable {
            let repeated =
                evaluate_current_release_phase_acceptance(archive, &current, now, evaluator)?;
            assert_eq!(repeated.current_evaluation(), result.current_evaluation());
            assert_eq!(repeated.status(), result.status());
            assert_eq!(repeated.reasons(), result.reasons());
            let plain = context_only_authority(authority, evaluator.trust_configuration())?;
            let plain_prepared = eqm_application::prepare_protected_obligations(
                session.finalized(),
                EvaluationMode::Release,
                &plain.selection,
                Some(&plain),
                evaluator.request().release_context(),
            )?;
            let plain_receipt = plain_prepared
                .evaluator_receipt()
                .ok_or("context receipt")?;
            assert_eq!(plain_receipt.digest(), evaluator.digest());
            assert_ne!(plain_receipt.request(), evaluator.request());
            let refused =
                evaluate_current_release_phase_acceptance(archive, &current, now, plain_receipt)?;
            assert_ne!(refused.status(), CurrentAcceptanceStatus::Acceptable);
            assert!(
                refused
                    .reasons()
                    .contains(&CurrentAcceptanceReason::CurrentAuthorityMismatch)
            );
            let issued =
                issue_release_authorization(authorization, archive, &current, now, evaluator)?;
            let record = issued.record();
            assert_eq!(record.request_digest(), authorization.request().digest());
            assert_eq!(
                record.record().current_evaluation(),
                result.current_evaluation()
            );
            assert_eq!(record.record().issued_at().to_string(), now.to_string());
            assert_eq!(
                record.record().terms(),
                authorization.request().request().terms()
            );
            assert!(record.record().issued_at() < record.record().terms().valid_from);
            assert!(matches!(
                issue_release_authorization(pinned_record, archive, &current, now, evaluator),
                Err(ReleaseAuthorizationIssueError::RecordPin)
            ));
            let ReleaseEvaluation::CandidateReadiness(current_readiness) = &current else {
                return Err("expected current checked readiness".into());
            };
            let another_archive = fixture.assert_phase_replay(
                &session,
                &prepared,
                &identities,
                verifier,
                &[],
                current_readiness.decision(),
            )?;
            assert_ne!(
                archive.reference().decision(),
                another_archive.reference().decision()
            );
            assert!(matches!(
                issue_release_authorization(
                    authorization,
                    &another_archive,
                    &current,
                    now,
                    evaluator
                ),
                Err(ReleaseAuthorizationIssueError::Readiness)
            ));
            assert!(matches!(
                issue_release_authorization(
                    authorization,
                    archive,
                    &current,
                    now,
                    historical_evaluator,
                ),
                Err(ReleaseAuthorizationIssueError::CurrentAuthority)
            ));
            let wrong_time = "2026-08-08T00:00:04Z".parse()?;
            assert!(matches!(
                issue_release_authorization(
                    authorization,
                    archive,
                    &current,
                    wrong_time,
                    evaluator,
                ),
                Err(ReleaseAuthorizationIssueError::Time)
            ));
            let reused = evaluate_current_release_phase_acceptance(
                archive, &current, wrong_time, evaluator,
            )?;
            assert_ne!(reused.status(), CurrentAcceptanceStatus::Acceptable);
            assert!(
                reused
                    .reasons()
                    .contains(&CurrentAcceptanceReason::CurrentTimeMismatch)
            );
            assert!(
                !reused
                    .reasons()
                    .contains(&CurrentAcceptanceReason::ExpiredDecision)
            );
            issued_authorization = Some(issued);
        } else {
            assert!(matches!(
                issue_release_authorization(authorization, archive, &current, now, evaluator,),
                Err(ReleaseAuthorizationIssueError::CurrentAcceptance)
            ));
        }
    }
    let session = session_at(root, readiness_at)?;
    let store = session
        .evidence_store()?
        .ok_or("retained readiness store")?;
    let mut reader = ReadOnlyEvidenceIndex::open(&store)?.ok_or("retained readiness index")?;
    let retained = reader
        .read_decision_archive(
            archive.reference().decision(),
            NonZeroUsize::new(2 * eqm_domain::MAX_RAW_EVIDENCE_BYTES)
                .ok_or("archive read budget")?,
        )?
        .ok_or("retained readiness decision")?;
    assert_eq!(retained.reference(), archive.reference());
    assert_eq!(retained.decision().bytes(), archive.decision().bytes());
    issued_authorization.ok_or_else(|| "expected protected issuance from current readiness".into())
}

fn verify_rejections(
    authority: &mut SyntheticReleaseAuthority,
    session: &PreparedSession,
    deployed_fixture: &SnapshotFixture,
    ready_record: &ReleaseEvaluationContextV2Dto,
    readiness: &CandidateReadiness,
    deployment_at: UtcInstant,
    exact: ReleaseEvaluationPhaseV2Dto,
) -> Result<(), Box<dyn Error>> {
    let root = session.repository_root();
    let evaluated_at = session.evaluation_time();
    #[derive(Clone, Copy, Debug)]
    enum Control {
        UnapprovedPhase,
        MissingPredecessor,
        WrongContext,
        WrongDecision,
        WrongDeploymentRecord,
        SwappedReceipt,
        SwappedRuntime,
        ReencodedOriginals,
        FutureObservation,
    }

    let [alternate_receipt, alternate_runtime] = authority
        .snapshot
        .as_ref()
        .ok_or("release template")?
        .retain_reencoded_supporting(root)?
        .try_into()
        .map_err(|_| "two reencoded originals")?;
    for control in [
        Control::UnapprovedPhase,
        Control::MissingPredecessor,
        Control::WrongContext,
        Control::WrongDecision,
        Control::WrongDeploymentRecord,
        Control::SwappedReceipt,
        Control::SwappedRuntime,
        Control::ReencodedOriginals,
        Control::FutureObservation,
    ] {
        let mut pins = exact.clone();
        let ReleaseEvaluationPhaseV2Dto::DeployedConformance {
            readiness_context_digest,
            readiness_decision_digest,
            deployment_record_digest,
            deployment_receipt_digest,
            runtime_facts_digest,
            ..
        } = &mut pins
        else {
            return Err("deployment controls require a deployed context".into());
        };
        let foreign_pin = Sha256Digest::hash_content(b"another protected predecessor").to_string();
        match control {
            Control::UnapprovedPhase => {
                *deployment_receipt_digest = alternate_receipt.to_string();
                *runtime_facts_digest = alternate_runtime.to_string();
            }
            Control::WrongContext => *readiness_context_digest = foreign_pin,
            Control::WrongDecision => *readiness_decision_digest = foreign_pin,
            Control::WrongDeploymentRecord => *deployment_record_digest = foreign_pin,
            Control::SwappedReceipt => *deployment_receipt_digest = alternate_receipt.to_string(),
            Control::SwappedRuntime => *runtime_facts_digest = alternate_runtime.to_string(),
            _ => {}
        }
        let time = if matches!(control, Control::FutureObservation) {
            deployment_at
        } else {
            evaluated_at
        };
        let session = session_at(root, time)?;
        let context = context_at(ready_record, time, pins)?;
        if matches!(control, Control::UnapprovedPhase) {
            // The substituted context reaches authority preparation while
            // the operator still authorizes the original deployed phase.
            let error = match phase_inputs(&session, &context, authority) {
                Err(error) => error,
                Ok(_) => return Err("operator accepted the jointly substituted phase".into()),
            };
            assert!(
                matches!(
                    error.downcast_ref::<ProtectedPreparationError>(),
                    Some(ProtectedPreparationError::Authority(
                        AuthorityError::Invalid
                    ))
                ),
                "substituted phase must reach independent authority refusal: {error}"
            );
            continue;
        }
        pin_authority(authority, &context)?;
        let (phase, prepared, identities) = phase_inputs(&session, &context, authority)?;
        let template: &SnapshotFixture = authority.snapshot.as_ref().ok_or("release template")?;
        let mut supporting = template.supporting(SnapshotPhase::Deployed(&context));
        if matches!(control, Control::ReencodedOriginals) {
            for (input, replaced) in supporting
                .iter_mut()
                .zip([alternate_receipt, alternate_runtime])
            {
                input.raw = replaced;
            }
        }
        let error = match phase.evaluate(
            &prepared,
            ReleaseSnapshotInputs {
                capture: FreezeEvaluationRequest {
                    identities: &identities,
                    evaluator: prepared.evaluator_receipt(),
                    campaigns: &[],
                    subjects: deployed_fixture.subjects(),
                    supporting: &supporting,
                    verification: &[],
                    required_verification: &BTreeMap::new(),
                    comparisons: &BTreeMap::new(),
                    evaluated_at: time,
                    references: NonZeroUsize::new(32).ok_or("reference budget")?,
                    bytes: NonZeroUsize::new(512 * 1024).ok_or("byte budget")?,
                },
                facets: identities
                    .universe()
                    .coordinates()
                    .iter()
                    .cloned()
                    .map(|key| (key, None))
                    .collect(),
                verification: FrozenVerificationReports {
                    reports: &[],
                    future_skew: None,
                },
            },
            if matches!(control, Control::MissingPredecessor) {
                ReleasePredecessor::None
            } else {
                ReleasePredecessor::Readiness(readiness)
            },
        ) {
            Err(error) => error,
            Ok(_) => return Err(format!("{control:?} did not reject").into()),
        };
        match control {
            Control::WrongDeploymentRecord
            | Control::SwappedReceipt
            | Control::ReencodedOriginals => assert!(
                matches!(
                    error.downcast_ref::<FreezeEvaluationError>(),
                    Some(FreezeEvaluationError::Supporting(
                        SupportingRecordError::WrongContext
                    ))
                ),
                "{control:?}: {error}"
            ),
            Control::SwappedRuntime => assert_eq!(
                error.downcast_ref(),
                Some(&ReleaseEvaluationError::MissingOriginal)
            ),
            Control::FutureObservation => assert_eq!(
                error.downcast_ref(),
                Some(&ReleaseLifecycleTimeError::ObservationAfterEvaluation)
            ),
            _ => assert_eq!(
                error.downcast_ref(),
                Some(&ReleaseEvaluationError::Predecessor),
                "{control:?}: {error}"
            ),
        }
    }
    Ok(())
}
