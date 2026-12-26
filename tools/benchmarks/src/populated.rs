//! Populated native fixture and production-path timings.

use super::{duration_micros, duration_millis};
use eqm_application::acquisition::{
    AcquisitionRequest, LocalPlanApproval, VerificationExecutionRequest, VerificationScope,
    execute_verification_plan, prepare_verification_plan,
};
use eqm_application::evaluation::{StoredEvidenceDisposition, evaluate_stored_development};
use eqm_application::host_execution::{LocalHostPolicy, WorkerProtection};
use eqm_application::query::{prepare_development_decision, prepare_development_scope};
use eqm_application::session::{PreparedSession, SessionRequest, prepare};
use eqm_application::{PolicySelectionRequest, ProfileSelection, host_evaluation_second};
use eqm_domain::{
    AttemptAggregate, DurationMillis, EnvironmentName, PlanId, PositiveCount, RepoPath, Revision,
    RunnerBackend, RunnerId, Sha256Digest, TargetId, TrustLevel, UnitId,
};
use eqm_engine::{
    MatrixKind, VerificationBinding, VerificationCheck, VerificationDimension, VerificationFacts,
    VerificationObject, VerificationReason, VerificationStatus, assess_independent_verification,
    generate_evaluated_matrix,
};
use eqm_manifest::{canonicalize_graph_v2, canonicalize_target_configuration_v2};
use eqm_mcp::{McpResourceUri, PreparedMcpSession, read_resource};
use eqm_protocol::{
    EvidenceSubjectV2Dto, FactValueV2Dto, RUNTIME_FACTS_SCHEMA_V2, RuntimeFactsV2Dto,
    canonical_member_bytes,
};
use eqm_runner::{CancellationToken, RunnerResolutionAuthority};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

mod storage_load;
use storage_load::{contended_capture, store_bytes};

const TARGETS: [&str; 3] = ["android", "ios", "web"];
const REGIONS: [&str; 2] = ["us", "eu"];
const INVOCATIONS: usize = 7;
const SAMPLES: usize = 7;
const OBLIGATIONS: usize = 6;
const CAMPAIGNS: usize = 3;

const PROGRAM: &str = r#"#!/bin/sh
outcome=$(/bin/cat ../../benchmark-outcome) || exit 1
case "$outcome" in
  passed) passed=1; failed=0 ;;
  failed) passed=0; failed=1 ;;
  *) exit 1 ;;
esac
printf '{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json","selector":%s,"attempts":[{"number":1,"outcome":"%s","started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","message":null}],"counts":{"selected":1,"passed":%s,"failed":%s,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","attachments":[]}\n' "$1" "$outcome" "$passed" "$failed" > "$2"
"#;

pub(super) fn measure() -> Result<Value, Box<dyn Error>> {
    let repository = materialize_fixture()?;
    let root = repository.path();
    let request = SessionRequest::new(None, host_evaluation_second()?);
    let cold_started = Instant::now();
    let initial = prepare(&request, root)?;
    let cold_prepare_us = duration_micros(cold_started.elapsed())?;
    if initial.finalized().graph().targets().len() != TARGETS.len()
        || initial.finalized().graph().surfaces().len() != 2
    {
        return Err("populated fixture has the wrong graph shape".into());
    }
    let canonical_started = Instant::now();
    let canonical = canonicalize_graph_v2(initial.finalized().graph())?;
    let canonical_us = duration_micros(canonical_started.elapsed())?;
    let selections = REGIONS
        .map(selection)
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
    let acquisition_started = Instant::now();
    let histories = seed_histories(&initial, &request, root, &selections)?;
    let acquisition_ms = duration_millis(acquisition_started.elapsed())?;

    let sampled = SessionRequest::new(None, host_evaluation_second()?);
    let workspace = prepare(&sampled, root)?;
    let runtime = runtime_originals(&workspace)?;
    let reference = sample(&workspace, &selections, &runtime)?;
    let mut timings = BTreeMap::<_, Vec<_>>::new();
    for _ in 0..SAMPLES {
        let measured = sample(&workspace, &selections, &runtime)?;
        if measured.identity != reference.identity {
            return Err("populated benchmark evaluation changed during sampling".into());
        }
        for (stage, elapsed) in measured.timings {
            timings.entry(stage).or_default().push(elapsed);
        }
    }
    let mut contention = Vec::new();
    for iteration in 0..SAMPLES {
        contention.push(contended_capture(
            &workspace,
            &selections,
            &runtime,
            &histories.selection,
            &reference.identity,
            iteration,
        )?);
    }
    let contended_store = store_bytes(root)?;
    if histories
        .store_bytes
        .last()
        .is_none_or(|seeded| contended_store <= *seeded)
    {
        return Err("synthetic journal did not grow the populated store".into());
    }
    Ok(json!({
        "targets": TARGETS,
        "regions": REGIONS,
        "invocations_per_campaign": INVOCATIONS,
        "campaigns": CAMPAIGNS,
        "native_originals": histories.originals,
        "cold_prepare_us": cold_prepare_us,
        "canonical_us": canonical_us,
        "canonical_bytes": canonical.bytes().len(),
        "native_acquisition_ms": acquisition_ms,
        "samples_us": timings,
        "campaign_store_bytes": histories.store_bytes,
        "contended_store_bytes": contended_store,
        "contention": contention,
        "semantic_checks": reference.identity,
    }))
}

struct ApprovedSelection {
    plan: PlanId,
    digest: Sha256Digest,
    name: String,
    cases: Vec<String>,
}

struct Histories {
    originals: usize,
    store_bytes: Vec<u64>,
    selection: ApprovedSelection,
}

fn selection(region: &str) -> Result<PolicySelectionRequest, Box<dyn Error>> {
    Ok(PolicySelectionRequest::development(
        None,
        vec![ProfileSelection::new(
            "audience.default".parse()?,
            None,
            vec![("region".parse()?, Some(region.parse()?))],
        )],
    ))
}

fn seed_histories(
    workspace: &PreparedSession,
    request: &SessionRequest,
    root: &Path,
    selections: &[PolicySelectionRequest],
) -> Result<Histories, Box<dyn Error>> {
    let host = fixture_host(root)?;
    let cancellation = CancellationToken::default();
    let mut originals = BTreeSet::new();
    let mut storage = vec![store_bytes(root)?];
    let mut approved = None;
    for (index, selection) in selections.iter().enumerate() {
        let scope = VerificationScope {
            selection,
            unit: None,
            target: None,
            offline: false,
        };
        let plan = prepare_verification_plan(workspace, &scope)?;
        let preview = plan.preview()?;
        if !preview.unresolved.is_empty() || preview.invocations.len() != INVOCATIONS {
            return Err("populated fixture does not admit every native selection".into());
        }
        let digest = preview
            .plan_digest
            .as_deref()
            .ok_or("unapproved native fixture")?
            .parse()?;
        let approval = LocalPlanApproval::new(AcquisitionRequest::new(digest), &host);
        if approved.is_none() {
            let invocation = preview
                .invocations
                .first()
                .ok_or("contention fixture selection")?;
            approved = Some((
                digest,
                invocation.selection.clone(),
                invocation.expected_cases.clone(),
            ));
        }
        for (outcome, expected) in [
            ("passed", AttemptAggregate::Satisfied),
            ("failed", AttemptAggregate::Failed),
        ]
        .into_iter()
        .take(index + 1)
        {
            fs::write(root.join("benchmark-outcome"), outcome.as_bytes())?;
            let execution = execute_verification_plan(
                &plan,
                &VerificationExecutionRequest {
                    preparation: request,
                    start: root,
                    host: Some(&host),
                    approval: Some(&approval),
                    secret_provider: None,
                    cancellation: &cancellation,
                },
            )?;
            if execution.cancelled
                || execution.publications.len() != INVOCATIONS
                || execution
                    .publications
                    .iter()
                    .any(|result| result.aggregate != expected)
            {
                return Err(
                    "native fixture does not preserve its exact passing and failing cases".into(),
                );
            }
            originals.extend(execution.publications.into_iter().map(|value| value.digest));
            storage.push(store_bytes(root)?);
        }
    }
    if originals.len() != INVOCATIONS * CAMPAIGNS {
        return Err(
            "populated fixture reused a physical original across distinct dispositions".into(),
        );
    }
    if !storage.windows(2).all(|pair| pair[1] > pair[0]) {
        return Err("the native fixture did not record storage growth for every campaign".into());
    }
    let (digest, name, cases) = approved.ok_or("approved fixture contention selection")?;
    let captured = prepare_development_decision(workspace, &selections[0])?;
    let expected_digest = digest.to_string();
    let receipt = captured
        .scope()
        .universe()
        .coordinates()
        .iter()
        .filter_map(|key| captured.explain(key).and_then(|entry| entry.observations))
        .flat_map(BTreeMap::iter)
        .map(|(entry, disposition)| entry.describe(*disposition))
        .find(|entry| entry["plan_digest"] == expected_digest && entry["selection"] == name)
        .ok_or("recorded plan for benchmark contention")?;
    let plan = receipt["plan"]
        .as_str()
        .ok_or("fixture plan identity")?
        .parse()?;
    Ok(Histories {
        originals: originals.len(),
        store_bytes: storage,
        selection: ApprovedSelection {
            plan,
            digest,
            name,
            cases,
        },
    })
}

fn fixture_host(root: &Path) -> Result<LocalHostPolicy, Box<dyn Error>> {
    let id = RunnerId::new("runner.fixture")?;
    let authority = RunnerResolutionAuthority {
        id: id.clone(),
        revision: Revision::new(1)?,
        backends: BTreeSet::from([RunnerBackend::Local]),
        repository_programs: BTreeMap::from([(
            RepoPath::new("scripts/fixture-runner")?,
            Sha256Digest::hash_content(PROGRAM.as_bytes()),
        )]),
        backend_guarantees: BTreeMap::new(),
        maximum_timeout: DurationMillis::new(5_000)?,
        maximum_output_bytes: PositiveCount::new(65_536)?,
        maximum_concurrency: PositiveCount::ONE,
    };
    Ok(LocalHostPolicy {
        protection: WorkerProtection::Development,
        development_git: PathBuf::from("/usr/bin/git").canonicalize()?,
        workspace: root.canonicalize()?,
        targets: TARGETS
            .iter()
            .map(|target| RepoPath::new(format!("targets/{target}")))
            .collect::<Result<_, _>>()?,
        runners: BTreeMap::from([(id, authority)]),
        environment: BTreeSet::from([EnvironmentName::new("PATH")?]),
        secret_references: BTreeMap::new(),
        trusted_path: Some("/usr/bin:/bin".into()),
        allow_ambient_user_access: true,
        allow_ambient_network: true,
    })
}

fn materialize_fixture() -> Result<tempfile::TempDir, Box<dyn Error>> {
    let repository = tempfile::Builder::new()
        .prefix("eqm-bench-source-")
        .tempdir_in("/tmp")?;
    let root = repository.path();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/signup");
    fs::copy(source.join("eqm.toml.fixture"), root.join("eqm.toml"))?;
    fs::copy(source.join("eqm.lock"), root.join("eqm.lock"))?;
    copy_tree(&source.join("eqm"), &root.join("eqm"))?;
    copy_tree(&source.join("targets"), &root.join("targets"))?;
    let profile = root.join("eqm/profiles/default.toml");
    let original = fs::read_to_string(&profile)?;
    let expanded = original.replace("values = [\"us\"]", "values = [\"us\", \"eu\"]");
    if original == expanded {
        return Err("fixture profile shape changed".into());
    }
    fs::write(profile, expanded)?;
    fs::write(root.join(".gitignore"), ".eqm/\n")?;
    fs::write(root.join("benchmark-outcome"), b"passed")?;
    fs::create_dir(root.join("scripts"))?;
    let program = root.join("scripts/fixture-runner");
    fs::write(&program, PROGRAM)?;
    fs::set_permissions(program, fs::Permissions::from_mode(0o700))?;
    for args in [
        &["init", "-q"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/eqm/benchmark",
        ],
        &["add", "."],
        &[
            "-c",
            "user.name=EQM Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "benchmark fixture",
        ],
    ] {
        if !Command::new("/usr/bin/git")
            .args(args)
            .current_dir(root)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_DATE", "2026-08-07T12:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-08-07T12:00:00Z")
            .status()?
            .success()
        {
            return Err("benchmark fixture Git initialization failed".into());
        }
    }
    Ok(repository)
}

fn copy_tree(source: &Path, target: &Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let destination = target.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &destination)?;
        } else {
            fs::copy(entry.path(), destination)?;
        }
    }
    Ok(())
}

struct RuntimeFixture {
    bytes: Vec<u8>,
    binding: VerificationBinding,
}

fn runtime_originals(workspace: &PreparedSession) -> Result<Vec<RuntimeFixture>, Box<dyn Error>> {
    use eqm_domain::{
        EvidenceScopeSubject, EvidenceSubject, ObligationDigest, TrustConfigurationDigest,
        UtcInstant,
    };

    let root = workspace.repository_root();
    let (repository, commit) = eqm_application::source::inspect_development_identity(
        root,
        &PathBuf::from("/usr/bin/git").canonicalize()?,
    )?;
    let now = workspace.evaluation_time();
    let expiry = UtcInstant::from_unix_parts(now.unix_seconds() + 3_600, 0)?;
    TARGETS
        .iter()
        .map(|target| {
            let target_id = TargetId::new(*target)?;
            let target_definition = workspace
                .finalized()
                .graph()
                .targets()
                .get(&target_id)
                .ok_or("runtime fixture target configuration")?;
            let configuration = canonicalize_target_configuration_v2(target_definition)?;
            let subject = EvidenceSubject::new(
                repository.clone(),
                Sha256Digest::hash_content(repository.as_str().as_bytes()),
                EvidenceScopeSubject::Target(target_id),
                commit.clone(),
                None,
                None,
                configuration.digest().as_digest(),
            );
            let mut object = json!({
                "schema": RUNTIME_FACTS_SCHEMA_V2.to_string(),
                "provider": "runtime.benchmark",
                "subject": EvidenceSubjectV2Dto::try_from(&subject)?,
                "target": target,
                "profile_values": [],
                "observed_at": now.to_string(),
                "expires_at": expiry.to_string(),
                "facts": [{
                    "surface": "account.create.signup.identifier",
                    "dimension": "route",
                    "key": "/signup",
                    "value": {"type": "boolean", "value": true},
                }],
                "producer": "producer://runtime/benchmark/fixture",
                "claimed_trust": "signed_ci",
            });
            let digest = Sha256Digest::hash_content(&canonical_member_bytes(&object)?);
            object["facts_digest"] = json!(digest.to_string());
            Ok(RuntimeFixture {
                bytes: serde_json::to_vec(&object)?,
                binding: VerificationBinding {
                    object: VerificationObject::Runtime(digest),
                    obligation: ObligationDigest::hash_content(target.as_bytes()),
                    subject,
                    grouped_subjects: None,
                    trust_configuration: TrustConfigurationDigest::hash_content(
                        b"benchmark trust floor",
                    ),
                    evaluated_at: now,
                },
            })
        })
        .collect()
}

struct Sample {
    identity: Value,
    timings: BTreeMap<&'static str, u64>,
}

fn sample(
    workspace: &PreparedSession,
    selections: &[PolicySelectionRequest],
    runtime: &[RuntimeFixture],
) -> Result<Sample, Box<dyn Error>> {
    let began = Instant::now();
    let mut identity = Vec::new();
    let mut timings = BTreeMap::new();
    for (index, selection) in selections.iter().enumerate() {
        let started = Instant::now();
        let (scope, identities) = prepare_development_scope(workspace.finalized(), selection)?;
        *timings.entry("scope").or_default() += duration_micros(started.elapsed())?;
        if identities.identities().len() != OBLIGATIONS {
            return Err(format!(
                "populated fixture derived {} required obligations",
                identities.identities().len()
            )
            .into());
        }
        let started = Instant::now();
        let evaluated = evaluate_stored_development(workspace, &scope)?;
        *timings.entry("stored_evaluation").or_default() += duration_micros(started.elapsed())?;
        let conformance = evaluated.conformance();
        if conformance.targets().len() != TARGETS.len() {
            return Err("populated evaluation lost a target".into());
        }
        let started = Instant::now();
        let matrix = generate_evaluated_matrix(
            MatrixKind::Conformance,
            conformance.resolution(),
            None,
            None,
        )?;
        let evidence =
            generate_evaluated_matrix(MatrixKind::Evidence, conformance.resolution(), None, None)?;
        *timings.entry("full_matrices").or_default() += duration_micros(started.elapsed())?;
        if matrix.rows.len() != 2
            || matrix.columns.len() != TARGETS.len()
            || matrix.cells.len() != OBLIGATIONS
            || evidence.rows.len() != 2
            || evidence.columns.len() != 1
            || evidence.cells.len() != 2
        {
            return Err("populated evaluation did not produce its complete matrices".into());
        }
        let started = Instant::now();
        let captured = prepare_development_decision(workspace, selection)?;
        let capture_bytes = serde_json::to_vec(captured.capture())?;
        *timings.entry("captured_audit_and_json").or_default() +=
            duration_micros(started.elapsed())?;
        let mut audits = 0;
        let mut denied_trust = 0;
        let mut ambiguous = 0;
        for key in scope.universe().coordinates() {
            let explanation = captured
                .explain(key)
                .ok_or("populated fixture explanation")?;
            if let Some(observations) = explanation.observations {
                audits += observations.len();
                denied_trust += observations
                    .values()
                    .filter(|status| **status == StoredEvidenceDisposition::InsufficientTrust)
                    .count();
                ambiguous += observations
                    .values()
                    .filter(|status| **status == StoredEvidenceDisposition::Ambiguous)
                    .count();
            }
        }
        let expected = if index == 0 {
            (OBLIGATIONS, 0)
        } else {
            (0, OBLIGATIONS * 2)
        };
        if audits != OBLIGATIONS * CAMPAIGNS || (denied_trust, ambiguous) != expected {
            return Err(format!(
                "fixture audit is inconsistent: {audits} observations, {denied_trust} trust refusals, {ambiguous} ambiguous originals"
            )
            .into());
        }
        let context_uri = McpResourceUri::Context(UnitId::new("account.create.signup.identifier")?);
        let mcp = PreparedMcpSession::new(workspace, selection);
        let started = Instant::now();
        let context = read_resource(&mcp, &context_uri)?;
        *timings.entry("populated_context").or_default() += duration_micros(started.elapsed())?;
        let envelope: Value = serde_json::from_str(&context.text)?;
        let context = &envelope["result"];
        if context["unit"] != "account.create.signup.identifier"
            || context["obligations"].as_array().map(Vec::len) != Some(TARGETS.len())
            || !context["evidence"]["records"]
                .as_array()
                .is_some_and(|records| !records.is_empty())
        {
            return Err(
                "populated context did not return its expected evidence and obligations".into(),
            );
        }
        identity.push(json!({
            "required_obligations": identities.identities().len(),
            "target_findings": conformance.targets().len(),
            "conformance_cells": matrix.cells.len(),
            "evidence_cells": evidence.cells.len(),
            "audited_observations": audits,
            "refused_trust": denied_trust,
            "ambiguous_originals": ambiguous,
            "audit_digest": Sha256Digest::hash_content(&capture_bytes).to_string(),
            "context_digest": Sha256Digest::hash_content(&canonical_member_bytes(&envelope)?).to_string(),
        }));
    }
    let started = Instant::now();
    let runtime_facts = check_runtime(runtime)?;
    timings.insert(
        "runtime_admission_and_trust",
        duration_micros(started.elapsed())?,
    );
    timings.insert("complete_capture", duration_micros(began.elapsed())?);
    Ok(Sample {
        identity: json!({"profiles": identity, "runtime_facts": runtime_facts}),
        timings,
    })
}

fn check_runtime(originals: &[RuntimeFixture]) -> Result<usize, Box<dyn Error>> {
    let mut facts = 0;
    for original in originals {
        let decoded = RuntimeFactsV2Dto::from_json(&original.bytes)?;
        let VerificationObject::Runtime(expected) = original.binding.object else {
            return Err("runtime fixture verification binding has the wrong object".into());
        };
        let now: eqm_domain::UtcInstantV2 = original.binding.evaluated_at.to_string().parse()?;
        if decoded.facts_digest.parse::<Sha256Digest>()? != expected
            || decoded.facts.len() != 1
            || decoded.subject != EvidenceSubjectV2Dto::try_from(&original.binding.subject)?
            || !decoded.facts.iter().any(|fact| {
                fact.dimension == "route"
                    && fact.key == "/signup"
                    && fact.value == FactValueV2Dto::Boolean(true)
            })
            || !(decoded.observed_at.get()..decoded.expires_at.get()).contains(&now)
        {
            return Err("runtime fixture lost its exact subject, identity, or observation".into());
        }
        let partial = VerificationFacts {
            binding: original.binding.clone(),
            checks: BTreeMap::from([
                (VerificationDimension::Subject, VerificationCheck::Passed),
                (VerificationDimension::Material, VerificationCheck::Passed),
                (
                    VerificationDimension::TemporalEligibility,
                    VerificationCheck::Passed,
                ),
            ]),
            effective_trust: None,
            source_content: None,
        };
        let assessment = assess_independent_verification(
            &original.binding,
            Some(&partial),
            TrustLevel::SignedCi,
        );
        if assessment.status() != VerificationStatus::Unknown
            || !assessment
                .reasons()
                .contains(&VerificationReason::MissingDimension(
                    VerificationDimension::Signature,
                ))
        {
            return Err("an unauthenticated fixture runtime claim was accepted".into());
        }
        facts += decoded.facts.len();
    }
    Ok(facts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn populated_fixture_exercises_native_histories_and_runtime_guards()
    -> Result<(), Box<dyn Error>> {
        let measured = measure()?;
        assert_eq!(measured["native_originals"], INVOCATIONS * CAMPAIGNS);
        assert_eq!(measured["semantic_checks"]["runtime_facts"], TARGETS.len());
        assert_eq!(
            measured["campaign_store_bytes"]
                .as_array()
                .ok_or("storage growth")?
                .len(),
            CAMPAIGNS + 1,
        );
        let contention = measured["contention"]
            .as_array()
            .ok_or("contention metrics")?;
        assert_eq!(contention.len(), SAMPLES);
        assert!(contention.iter().all(|sample| {
            sample["journal_events"] == 24
                && ["read_busy_us", "journal_us", "recovered_capture_us"]
                    .iter()
                    .all(|metric| sample[metric].as_u64().is_some_and(|duration| duration > 0))
        }));
        assert_eq!(
            measured["semantic_checks"]["profiles"]
                .as_array()
                .ok_or("profile metrics")?
                .len(),
            REGIONS.len()
        );
        assert_eq!(
            measured["samples_us"]["complete_capture"]
                .as_array()
                .ok_or("complete timings")?
                .len(),
            SAMPLES
        );
        Ok(())
    }
}
