//! Explicit bounded evidence runner execution and immutable result persistence.

use super::{CommandExecution, diff, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{PreparedSession, SessionRequest, prepare};
use chrono::{DateTime, SecondsFormat, Utc};
use eqm_application::acquisition_preview::{
    AcquisitionPreviewInput, MAX_PREVIEW_INVOCATIONS, preview_invocation,
};
use eqm_application::host_execution::{HostExecutionError, LocalHostPolicy};
use eqm_domain::{AttemptAggregate, EvidenceKind, Sha256Digest, TrustLevel, UtcInstant};
use eqm_protocol::{
    AcquisitionPreviewDto, AttachmentDto, CommandIdentity, EvaluationModeDto, EvidencePayloadDto,
    EvidenceResultDto, EvidenceSelectorDto, FacetStatusDto, InvocationContextDto,
    PlanResolutionErrorDto, ProfileValueDto, ReportEnvelope, VerifyResultDto,
};
use eqm_runner::{
    CancellationToken, InvocationBindings, LocalExecutionContext, execute_local_process,
    persist_evidence_result, read_test_result,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

/// Executes selected executable evidence specifications or reports a dry-run plan.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    execute_with_host(parsed, start, None)
}

fn execute_with_host(
    parsed: ParsedCli,
    start: &Path,
    host: Option<&LocalHostPolicy>,
) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let profiles = parsed.global.profiles.clone();
    let scenarios = parsed.global.scenarios.clone();
    let policy = parsed.global.policy.clone();
    let unit = option(&parsed, "--unit").map(str::to_owned);
    let target = option(&parsed, "--target").map(str::to_owned);
    let dry_run = parsed.command.options.contains_key("--dry-run");
    let affected = parsed.command.options.contains_key("--affected");
    if dry_run && affected {
        return Err("verify --dry-run --affected requires non-executing affected selection".into());
    }
    if affected && parsed.global.baseline.is_none() {
        return Err("verify --affected requires an exact baseline".into());
    }
    let request = SessionRequest::new(parsed.global, parsed.command.name);
    let session = prepare(&request, start)?;
    if affected {
        parsed_baseline(&session, start, &baseline_identity(&request)?)?;
    }
    let (selection, obligations) =
        evaluation::derive_with_policy(&session, policy.as_deref(), &profiles, &scenarios)?;
    let selected_profiles = profile_values(&selection)?;
    let graph = session.finalized().graph();
    if dry_run {
        if let Some(unit) = &unit
            && !graph.surfaces().keys().any(|id| id.as_str() == unit)
        {
            return Err("verify selected an unknown unit".into());
        }
        if let Some(target) = &target
            && !graph.targets().keys().any(|id| id.as_str() == target)
        {
            return Err("verify selected an unknown target".into());
        }
    }
    let mut plan = Vec::new();
    for binding in graph.bindings().values().filter(|binding| {
        unit.as_deref()
            .is_none_or(|value| binding.unit().as_str() == value)
            && target
                .as_deref()
                .is_none_or(|value| binding.target().as_str() == value)
    }) {
        for specification in binding
            .evidence()
            .values()
            .filter(|specification| specification.runner().is_some())
        {
            plan.push((binding, specification));
        }
    }
    if dry_run {
        let scenarios: BTreeSet<_> = scenarios.into_iter().collect();
        let context_digest = Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&(
            &selected_profiles,
            policy,
            scenarios,
            unit,
            target,
            offline,
        ))?);
        let preview = prepare_preview(&session, &plan, context_digest, offline)?;
        let exit_code = u8::from(!preview.unresolved.is_empty());
        let display = serde_json::to_string_pretty(&preview)?;
        let result = VerifyResultDto {
            kind: CommandIdentity::Verify,
            selection: plan
                .iter()
                .map(|(binding, specification)| format!("{}:{}", binding.id(), specification.id()))
                .collect::<BTreeSet<_>>(),
            evidence_results: BTreeSet::<String>::new(),
            summary: BTreeMap::new(),
            plan: Some(preview),
        };
        let mut report = render(
            &session,
            offline,
            result,
            exit_code,
            evaluation::scope_diagnostics(&obligations)?,
        )?;
        report.payload.human = display;
        return Ok(report);
    }
    let mut admitted = Vec::with_capacity(plan.len());
    for (binding, specification) in plan {
        let host = host.ok_or(HostExecutionError::MissingAuthority)?;
        if offline {
            return Err("offline runner execution requires a network-enforced backend".into());
        }
        let definition = selected_runner(&session, specification)?;
        let target_authority = session
            .finalized()
            .graph()
            .targets()
            .get(binding.target())
            .ok_or("binding target")?;
        host.resolve(
            session.repository_root(),
            target_authority.root(),
            definition,
        )?;
        admitted.push((
            binding,
            specification,
            definition,
            target_authority.root(),
            host,
        ));
    }
    let mut results = BTreeSet::new();
    let mut summary = BTreeMap::new();
    let mut failed = false;
    let mut trust_failed = false;
    for (binding, specification, definition, target, host) in admitted {
        // An earlier local process may have changed a later target directory.
        let (resolved, target_root) =
            host.resolve(session.repository_root(), target, definition)?;
        let runner_id = resolved.definition().id();
        let work = work_directory(session.repository_root())?;
        let result_file = tempfile::NamedTempFile::new_in(&work)?;
        let selector = specification.selector().ok_or("executable selector")?;
        let selector_json = serde_json::to_string(&EvidenceSelectorDto::from(selector))?;
        let bindings = InvocationBindings::new(
            target_root,
            &selector_json,
            result_file.path().to_path_buf(),
        )?;
        let report = execute_local_process(
            &resolved,
            &bindings,
            &LocalExecutionContext {
                workspace_root: session.repository_root().to_path_buf(),
                trusted_path: host.trusted_path.clone().unwrap_or_default(),
                secrets: BTreeMap::new(),
                cancellation: CancellationToken::default(),
            },
        )?;
        if !matches!(report.outcome, eqm_runner::ExecutionOutcome::Succeeded) {
            return Err(format!("runner `{runner_id}` failed with {:?}", report.outcome).into());
        }
        let normalized = read_test_result(&fs::read(result_file.path())?)?;
        if normalized.selector() != selector {
            return Err("runner result selector mismatch".into());
        }
        let minimum = specification
            .minimum_count()
            .unwrap_or(eqm_domain::PositiveCount::ONE);
        let insufficient_trust = obligations.obligations.values().any(|obligation| {
            obligation.key.unit == *binding.unit()
                && specification
                    .requirements()
                    .contains(&obligation.key.requirement)
                && specification.facets().contains(&obligation.key.facet)
                && matches!(
                    &obligation.key.subject,
                    eqm_engine::ScopeSubject::Target(target) if target == binding.target()
                )
                && obligation.strength.minimum_trust > TrustLevel::UntrustedLocal
        });
        trust_failed |= insufficient_trust;
        let status = if insufficient_trust {
            FacetStatusDto::Unknown
        } else {
            match normalized.execution().aggregate(minimum) {
                AttemptAggregate::Satisfied => FacetStatusDto::Satisfied,
                AttemptAggregate::Failed => FacetStatusDto::Failed,
                AttemptAggregate::Unstable => FacetStatusDto::Unstable,
                AttemptAggregate::Missing => FacetStatusDto::Missing,
                AttemptAggregate::Unknown => FacetStatusDto::Unknown,
            }
        };
        failed |= status != FacetStatusDto::Satisfied;
        *summary.entry(status).or_insert(0) += 1;
        let bytes = evidence_bytes(
            &session,
            binding,
            specification,
            resolved.digest(),
            &selected_profiles,
            &normalized,
        )?;
        let outcome = persist_evidence_result(session.repository_root(), &bytes)?;
        results.insert(outcome.digest.to_string());
    }
    let result = VerifyResultDto {
        kind: CommandIdentity::Verify,
        selection: BTreeSet::from_iter(results.iter().map(|digest| format!("evidence:{digest}"))),
        evidence_results: results,
        summary,
        plan: None,
    };
    render(
        &session,
        offline,
        result,
        if trust_failed {
            7
        } else if failed {
            1
        } else {
            0
        },
        evaluation::scope_diagnostics(&obligations)?,
    )
}

fn selected_runner<'a>(
    session: &'a PreparedSession,
    specification: &eqm_domain::EvidenceSpecification,
) -> Result<&'a eqm_domain::RunnerDefinition, Box<dyn Error>> {
    let id = specification.runner().ok_or("selection has no runner")?;
    let mut definitions = session
        .finalized()
        .graph()
        .runners()
        .values()
        .filter(|definition| definition.id() == id);
    let definition = definitions
        .next()
        .ok_or_else(|| format!("runner `{id}` is unavailable"))?;
    if definitions.next().is_some() {
        return Err(format!("runner `{id}` did not resolve uniquely").into());
    }
    Ok(definition)
}

fn prepare_preview(
    session: &PreparedSession,
    selected: &[(&eqm_domain::Binding, &eqm_domain::EvidenceSpecification)],
    context: Sha256Digest,
    offline: bool,
) -> Result<AcquisitionPreviewDto, Box<dyn Error>> {
    if selected.len() > MAX_PREVIEW_INVOCATIONS {
        return Err("acquisition preview exceeds the invocation limit".into());
    }
    let mut invocations = Vec::new();
    let mut unresolved = Vec::new();
    let mut remaining_bytes = 4 * eqm_domain::MAX_RAW_EVIDENCE_BYTES;
    let mut remaining_payload = eqm_domain::MAX_RAW_EVIDENCE_BYTES;
    for (binding, specification) in selected {
        let resolved = (|| -> Result<_, Box<dyn Error>> {
            let runner = selected_runner(session, specification)?;
            let target = session
                .finalized()
                .graph()
                .targets()
                .get(binding.target())
                .ok_or("target is unavailable")?;
            let selector = specification
                .selector()
                .ok_or("evidence selector is unavailable")?;
            Ok(preview_invocation(
                &AcquisitionPreviewInput {
                    workspace: session.repository_root(),
                    binding: binding.id(),
                    specification: specification.id(),
                    target: binding.target(),
                    target_root: target.root(),
                    selector,
                    runner,
                    offline,
                },
                &mut remaining_bytes,
            )?)
        })();
        match resolved {
            Ok(invocation) => {
                remaining_payload = remaining_payload
                    .checked_sub(serde_json::to_vec(&invocation)?.len())
                    .ok_or("acquisition preview exceeds the plan byte limit")?;
                invocations.push(invocation);
            }
            Err(error) => unresolved.push(PlanResolutionErrorDto {
                selection: format!("{}:{}", binding.id(), specification.id()),
                reason: error.to_string(),
            }),
        }
    }
    Ok(AcquisitionPreviewDto::new(
        session.workspace_digest(),
        context,
        invocations,
        unresolved,
    )?)
}

fn baseline_identity(request: &SessionRequest) -> Result<String, Box<dyn Error>> {
    request
        .global
        .baseline
        .clone()
        .ok_or_else(|| "verify --affected requires an exact baseline".into())
}

fn parsed_baseline(
    session: &PreparedSession,
    start: &Path,
    identity: &str,
) -> Result<PreparedSession, Box<dyn Error>> {
    diff::prepare_identity(identity, session, start)
}

fn evidence_bytes(
    session: &PreparedSession,
    binding: &eqm_domain::Binding,
    specification: &eqm_domain::EvidenceSpecification,
    runner_digest: Sha256Digest,
    profiles: &[ProfileValueDto],
    normalized: &eqm_runner::NormalizedTestResult,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let repository = repository_identity(session.repository_root())?;
    let source_commit = git_output(session.repository_root(), &["rev-parse", "HEAD"])?;
    let coordinate = format!("{}:{}", binding.id(), specification.id());
    let coordinate_digest = Sha256Digest::hash_content(coordinate.as_bytes());
    let payload = match specification.kind() {
        EvidenceKind::StructuralCheck => EvidencePayloadDto::StructuralCheck {
            execution: normalized.execution().into(),
        },
        EvidenceKind::Test => EvidencePayloadDto::Test {
            execution: normalized.execution().into(),
        },
        EvidenceKind::Snapshot => EvidencePayloadDto::Snapshot {
            execution: normalized.execution().into(),
        },
        _ => return Err("non-executable evidence reached runner execution".into()),
    };
    let mut value = serde_json::to_value(EvidenceResultDto {
        schema: eqm_protocol::EVIDENCE_RESULT_SCHEMA.to_string(),
        id: String::new(),
        subject: eqm_protocol::EvidenceSubjectDto {
            repository: repository.clone(),
            repository_id_digest: Sha256Digest::hash_content(repository.as_bytes()).to_string(),
            scope: eqm_protocol::ScopeSubjectDto::Target {
                target: binding.target().as_str().to_owned(),
            },
            source_commit,
            build_id: None,
            artifact_digest: None,
            target_configuration_digest: session.workspace_digest().to_string(),
        },
        target: binding.target().as_str().to_owned(),
        unit: binding.unit().as_str().to_owned(),
        requirements: specification
            .requirements()
            .iter()
            .map(ToString::to_string)
            .collect(),
        facets: specification
            .facets()
            .iter()
            .map(ToString::to_string)
            .collect(),
        kind: specification.kind().to_string(),
        evidence_spec_digest: coordinate_digest.to_string(),
        contract_digest: session.workspace_digest().to_string(),
        binding_digest: coordinate_digest.to_string(),
        policy_digest: session.workspace_digest().to_string(),
        runner_digest: Some(runner_digest.to_string()),
        adapter_digest: None,
        runtime_facts_digest: None,
        release_record_digest: None,
        profile_values: profiles.to_vec(),
        producer: "producer://local/eqm/v1".to_owned(),
        claimed_trust: "untrusted_local".to_owned(),
        observed_at: evaluated_at()?.to_string(),
        payload,
        attachments: normalized
            .attachments()
            .values()
            .map(AttachmentDto::from)
            .collect(),
        result_digest: String::new(),
    })?;
    {
        let object = value.as_object_mut().ok_or("evidence object")?;
        object.remove("id");
        object.remove("result_digest");
    }
    let digest = Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&value)?).to_string();
    let object = value.as_object_mut().ok_or("evidence object")?;
    object.insert("id".to_owned(), Value::String(digest.clone()));
    object.insert("result_digest".to_owned(), Value::String(digest));
    Ok(serde_json::to_vec(&value)?)
}

fn profile_values(
    selection: &eqm_engine::SelectedPolicyProfiles<'_>,
) -> Result<Vec<ProfileValueDto>, Box<dyn Error>> {
    let mut values = Vec::new();
    for selected in selection.profiles().values() {
        for (dimension, value) in selected.values() {
            values.push(ProfileValueDto::from_parts(
                selected.id(),
                selected.revision(),
                dimension,
                value.as_ref().ok_or("unknown selected profile value")?,
            ));
        }
    }
    values.sort_unstable();
    Ok(values)
}

fn work_directory(root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let generated = root.join(".eqm");
    let work = generated.join("work");
    for dir in [&generated, &work] {
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        if !fs::symlink_metadata(dir)?.is_dir() {
            return Err("unsafe generated work directory".into());
        }
    }
    Ok(work)
}

fn repository_identity(root: &Path) -> Result<String, Box<dyn Error>> {
    Ok(eqm_application::source::repository_identity(root)?
        .as_str()
        .to_owned())
}

fn git_output(root: &Path, arguments: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(root)
        .output()?;
    if !output.status.success() {
        return Err("Git identity acquisition failed".into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn render<S: serde::Serialize, E: serde::Serialize>(
    session: &PreparedSession,
    offline: bool,
    result: VerifyResultDto<S, E>,
    exit_code: u8,
    scope_diagnostics: Vec<eqm_domain::Diagnostic>,
) -> Result<CommandExecution, Box<dyn Error>> {
    let envelope = ReportEnvelope::new(
        CommandIdentity::Verify,
        Some(session.workspace_digest()),
        context(offline)?,
        Some(result),
        scope_diagnostics
            .iter()
            .map(eqm_protocol::DiagnosticDto::from_domain)
            .collect(),
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human: if exit_code == 0 {
                "verification completed"
            } else {
                "verification found blocking evidence"
            }
            .to_owned(),
            json: serde_json::from_slice(&envelope.to_json()?)?,
            sarif: None,
            markdown: None,
        },
        exit_code,
    })
}

fn option<'a>(parsed: &'a ParsedCli, name: &str) -> Option<&'a str> {
    parsed
        .command
        .options
        .get(name)
        .and_then(|values| values.first())
        .and_then(Option::as_deref)
}

fn evaluated_at() -> Result<UtcInstant, Box<dyn Error>> {
    let value: DateTime<Utc> = SystemTime::now().into();
    Ok(value.to_rfc3339_opts(SecondsFormat::Secs, true).parse()?)
}

fn context(offline: bool) -> Result<InvocationContextDto<(), ()>, Box<dyn Error>> {
    Ok(InvocationContextDto::new(
        EvaluationModeDto::Development,
        Vec::new(),
        None,
        None,
        offline,
        evaluated_at()?,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ParseOutcome, parse};

    #[test]
    fn dry_run_returns_an_exact_plan_without_execution_or_writes() -> Result<(), Box<dyn Error>> {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        for path in ["apps/android/gradlew", "apps/ios/bin/run-xctest"] {
            let executable = root.join(path);
            fs::create_dir_all(executable.parent().ok_or("fixture program parent")?)?;
            fs::write(
                &executable,
                b"#!/bin/sh\n/usr/bin/touch launched\nexit 99\n",
            )?;
            #[cfg(unix)]
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        }
        let args = ["verify", "--dry-run", "--format", "json", "--no-progress"];
        let ParseOutcome::Run(parsed) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let execution = execute(parsed, root)?;
        assert_eq!(execution.exit_code, 0);
        assert!(
            !execution.payload.json["result"]["selection"]
                .as_array()
                .ok_or("selection")?
                .is_empty()
        );
        let plan = &execution.payload.json["result"]["plan"];
        let tasks = plan["invocations"].as_array().ok_or("invocations")?;
        assert_eq!(tasks.len(), 2);
        let android = &tasks[0];
        assert_eq!(android["executable"], "apps/android/gradlew");
        assert_eq!(android["cwd"], "apps/android");
        assert_eq!(android["argv"][2]["kind"], "selector");
        assert_eq!(
            android["expected_cases"][0],
            "signupIdentifierDefaultsToEmail"
        );
        assert_eq!(android["environment"]["PATH"]["kind"], "trusted_path");
        assert_eq!(android["ambient_access_requires_approval"], true);
        assert_eq!(android["enforced_guarantees"], serde_json::json!([]));
        assert_eq!(android["timeout_ms"], 60000);
        assert!(
            android["result_path"]
                .as_str()
                .is_some_and(|path| path.ends_with("/result.json"))
        );
        assert!(plan["plan_digest"].as_str().is_some());
        assert!(!root.join(".eqm").exists());
        assert!(!root.join("apps/android/launched").exists());

        #[cfg(unix)]
        {
            let foreign = tempfile::tempdir()?;
            std::os::unix::fs::symlink(foreign.path(), root.join(".eqm"))?;
            let ParseOutcome::Run(aliased) = parse(args)? else {
                return Err("unexpected help".into());
            };
            let aliased = execute(aliased, root)?;
            assert_eq!(aliased.exit_code, 1);
            assert_eq!(
                aliased.payload.json["result"]["plan"]["unresolved"][0]["reason"],
                "result destination is occupied or outside its workspace path"
            );
            assert!(fs::read_dir(foreign.path())?.next().is_none());
            fs::remove_file(root.join(".eqm"))?;
        }

        let ParseOutcome::Run(offline) = parse(["--offline", "verify", "--dry-run"])? else {
            return Err("unexpected help".into());
        };
        let offline = execute(offline, root)?;
        assert_eq!(offline.exit_code, 1);
        assert_eq!(
            offline.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "backend cannot enforce the requested host capabilities"
        );

        let ParseOutcome::Run(same) = parse(args)? else {
            return Err("unexpected help".into());
        };
        assert_eq!(*plan, execute(same, root)?.payload.json["result"]["plan"]);
        fs::write(root.join("apps/android/gradlew"), b"#!/bin/sh\nexit 88\n")?;
        let ParseOutcome::Run(changed) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let changed = execute(changed, root)?.payload.json;
        assert_ne!(
            plan["plan_digest"],
            changed["result"]["plan"]["plan_digest"]
        );
        fs::remove_file(root.join("apps/ios/bin/run-xctest"))?;
        let ParseOutcome::Run(missing) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let missing = execute(missing, root)?;
        assert_eq!(missing.exit_code, 1);
        assert!(missing.payload.json["result"]["plan"]["plan_digest"].is_null());
        assert_eq!(
            missing.payload.json["result"]["plan"]["unresolved"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        let file = fs::OpenOptions::new()
            .write(true)
            .open(root.join("apps/android/gradlew"))?;
        file.set_len(eqm_domain::MAX_RAW_EVIDENCE_BYTES as u64 + 1)?;
        drop(file);
        let ParseOutcome::Run(oversized) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let oversized = execute(oversized, root)?;
        assert_eq!(oversized.exit_code, 1);
        assert_eq!(
            oversized.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "executable exceeds the remaining preview byte limit"
        );
        assert!(!root.join(".eqm").exists());
        Ok(())
    }

    #[test]
    fn dry_run_distinguishes_empty_selections_and_refuses_commit_materialization()
    -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        for (option, message) in [
            ("--target", "verify selected an unknown target"),
            ("--unit", "verify selected an unknown unit"),
        ] {
            let ParseOutcome::Run(unknown) = parse(["verify", "--dry-run", option, "unknown"])?
            else {
                return Err("unexpected help".into());
            };
            assert_eq!(
                execute(unknown, repository.path())
                    .err()
                    .map(|error| error.to_string()),
                Some(message.to_owned())
            );
        }
        let ParseOutcome::Run(empty) =
            parse(["verify", "--dry-run", "--unit", "account.create.signup.otp"])?
        else {
            return Err("unexpected help".into());
        };
        let empty = execute(empty, repository.path())?;
        assert_eq!(empty.exit_code, 0);
        assert_eq!(
            empty.payload.json["result"]["plan"]["invocations"],
            serde_json::json!([])
        );
        assert!(empty.payload.json["result"]["plan"]["plan_digest"].is_string());

        let ParseOutcome::Run(affected) = parse([
            "--baseline",
            "0123456789abcdef0123456789abcdef01234567",
            "verify",
            "--dry-run",
            "--affected",
        ])?
        else {
            return Err("unexpected help".into());
        };
        assert_eq!(
            execute(affected, &repository.path().join("unavailable"))
                .err()
                .map(|error| error.to_string()),
            Some(
                "verify --dry-run --affected requires non-executing affected selection".to_owned()
            )
        );
        assert!(!repository.path().join(".eqm").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn dry_run_requires_a_usable_native_environment_and_working_directory()
    -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let runner_path = root.join("eqm/runners/runner.android.toml");
        let runner = fs::read_to_string(&runner_path)?;
        let executable = root.join("apps/android/gradlew");
        fs::create_dir_all(executable.parent().ok_or("fixture program parent")?)?;
        fs::write(&executable, b"#!/bin/sh\nexit 82\n")?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        let destination = ".eqm/work/binding.android.auth_signup/identifier_behavior";
        let args = ["verify", "--dry-run", "--target", "android"];
        let run = |manifest: String| -> Result<_, Box<dyn Error>> {
            fs::write(&runner_path, manifest)?;
            let ParseOutcome::Run(parsed) = parse(args)? else {
                return Err("unexpected help".into());
            };
            execute(parsed, root)
        };
        let repository_cwd = run(runner.replace("{target_root}", destination))?;
        assert_eq!(repository_cwd.exit_code, 1);
        assert_eq!(
            repository_cwd.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "working directory is unavailable or outside its workspace path"
        );
        let result_cwd = run(runner.replace("{target_root}", "{result_path}"))?;
        assert_eq!(result_cwd.exit_code, 0);
        assert_eq!(
            result_cwd.payload.json["result"]["plan"]["invocations"][0]["cwd"],
            destination
        );

        let container = run(runner.replace("backend = \"local\"", "backend = \"container\""))?;
        assert_eq!(container.exit_code, 1);
        assert!(container.payload.json["result"]["plan"]["plan_digest"].is_null());
        assert_eq!(
            container.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "backend cannot enforce the requested host capabilities"
        );

        let literal = run(runner.replace(
            "source = \"trusted_path\"",
            "source = \"literal\"\nvalue = \"/bin\"",
        ))?;
        assert_eq!(literal.exit_code, 1);
        assert!(literal.payload.json["result"]["plan"]["plan_digest"].is_null());
        assert_eq!(
            literal.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "environment source is unavailable for the native backend"
        );
        assert!(!root.join(".eqm").exists());
        Ok(())
    }

    #[cfg(unix)]
    fn fixture_host(
        root: &Path,
        target: &str,
        runner: &str,
        program: &str,
        approved_bytes: &[u8],
    ) -> Result<LocalHostPolicy, Box<dyn Error>> {
        use eqm_domain::{
            DurationMillis, EnvironmentName, PositiveCount, RepoPath, Revision, RunnerBackend,
            RunnerId,
        };
        let id = RunnerId::new(runner)?;
        let authority = eqm_runner::RunnerResolutionAuthority {
            id: id.clone(),
            revision: Revision::new(1)?,
            backends: BTreeSet::from([RunnerBackend::Local]),
            repository_programs: BTreeMap::from([(
                RepoPath::new(program)?,
                Sha256Digest::hash_content(approved_bytes),
            )]),
            backend_guarantees: BTreeMap::new(),
            maximum_timeout: DurationMillis::new(60_000)?,
            maximum_output_bytes: PositiveCount::new(1_048_576)?,
            maximum_concurrency: PositiveCount::ONE,
        };
        Ok(LocalHostPolicy {
            workspace: root.canonicalize()?,
            targets: BTreeSet::from([RepoPath::new(target)?]),
            runners: BTreeMap::from([(id, authority)]),
            environment: BTreeSet::from([EnvironmentName::new("PATH")?]),
            trusted_path: Some("/usr/bin:/bin".into()),
            allow_ambient_user_access: true,
            allow_ambient_network: true,
        })
    }

    #[cfg(unix)]
    #[test]
    fn runner_authority_binds_independently_approved_executable_bytes() -> Result<(), Box<dyn Error>>
    {
        use eqm_domain::{
            ArgumentTemplate, DurationMillis, EnvironmentBinding, EnvironmentName,
            EnvironmentSource, Extensions, PositiveCount, RepoPath, Revision, RunnerBackend,
            RunnerDefinition, RunnerId, RunnerLimits, RunnerProgram, SelectorText,
        };

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let relative = "bin/runner";
        let absolute = root.join(relative);
        fs::create_dir_all(absolute.parent().ok_or("program parent")?)?;
        fs::write(&absolute, b"#!/bin/sh\nexit 0\n")?;
        let definition_for = |environment| -> Result<RunnerDefinition, Box<dyn Error>> {
            Ok(RunnerDefinition::new(
                RunnerId::new("runner.tests")?,
                Revision::new(1)?,
                vec!["owner://team/platform".parse()?],
                RunnerBackend::Local,
                RunnerProgram::Repository(RepoPath::new(relative)?),
                vec![ArgumentTemplate::SelectorJson],
                None,
                environment,
                Vec::new(),
                RunnerLimits::new(
                    DurationMillis::new(30_000)?,
                    PositiveCount::new(1_024)?,
                    None,
                )?,
                Vec::new(),
                Extensions::default(),
            )?)
        };
        let definition = definition_for(Vec::new())?;

        let mut host = fixture_host(
            root,
            "bin",
            "runner.tests",
            relative,
            b"#!/bin/sh\nexit 0\n",
        )?;
        let target = RepoPath::new("bin")?;
        let literal = definition_for(vec![EnvironmentBinding::new(
            EnvironmentName::new("PATH")?,
            EnvironmentSource::Literal(SelectorText::new("relative")?),
        )?])?;
        assert!(matches!(
            host.resolve(root, &target, &literal),
            Err(HostExecutionError::EnvironmentDenied)
        ));
        assert!(!root.join(".eqm").exists());
        let (first, resolved_target) = host.resolve(root, &target, &definition)?;
        let later = RepoPath::new("later")?;
        fs::create_dir(root.join(later.as_str()))?;
        host.targets.insert(later.clone());
        host.resolve(root, &later, &definition)?;
        fs::rename(root.join(later.as_str()), root.join("unapproved"))?;
        std::os::unix::fs::symlink(root.join("unapproved"), root.join(later.as_str()))?;
        assert!(matches!(
            host.resolve(root, &later, &definition),
            Err(HostExecutionError::PathDenied)
        ));
        fs::write(&absolute, b"#!/bin/sh\nexit 1\n")?;
        let bindings = InvocationBindings::new(resolved_target, "{}", root.join("fixture-result"))?;
        let context = LocalExecutionContext {
            workspace_root: root.to_path_buf(),
            trusted_path: "".into(),
            secrets: BTreeMap::new(),
            cancellation: CancellationToken::default(),
        };
        assert!(matches!(
            execute_local_process(&first, &bindings, &context),
            Err(eqm_runner::LocalExecutionError::ProgramDigestMismatch)
        ));
        let (unchanged, _) = host.resolve(root, &target, &definition)?;
        assert_eq!(first.identity_v2(), unchanged.identity_v2());
        host = fixture_host(
            root,
            "bin",
            "runner.tests",
            relative,
            b"#!/bin/sh\nexit 1\n",
        )?;
        let (second, _) = host.resolve(root, &target, &definition)?;
        assert_ne!(first.identity_v2(), second.identity_v2());
        assert_ne!(first.canonical_bytes(), second.canonical_bytes());

        host.allow_ambient_network = false;
        assert!(matches!(
            host.resolve(root, &target, &definition),
            Err(HostExecutionError::AmbientAccessDenied)
        ));
        host.allow_ambient_network = true;
        let runner = host
            .runners
            .get_mut(definition.id())
            .ok_or("fixture authority")?;
        runner.maximum_timeout = DurationMillis::new(1)?;
        assert!(matches!(
            host.resolve(root, &target, &definition),
            Err(HostExecutionError::Runner(
                eqm_runner::RunnerResolutionError::TimeoutExceedsAuthority
            ))
        ));
        fs::remove_file(&absolute)?;
        std::os::unix::fs::symlink(root.join("missing"), &absolute)?;
        assert!(matches!(
            host.resolve(root, &target, &definition),
            Err(HostExecutionError::PathDenied)
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn fake_runner_writes_one_valid_immutable_result() -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/android-ios");
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::copy(source.join("eqm.toml"), root.join("eqm.toml"))?;
        fs::copy(source.join("eqm.lock"), root.join("eqm.lock"))?;
        copy_tree(&source.join("eqm"), &root.join("eqm"))?;
        fs::create_dir_all(root.join("apps/android"))?;
        let script = root.join("apps/android/gradlew");
        fs::write(
            &script,
            r##"#!/bin/sh
if [ -f ../inject-path-replacement ]; then
    /bin/mv ../ios ../unapproved || exit 1
    /bin/ln -s unapproved ../ios || exit 1
    /usr/bin/touch ../first-replaced || exit 1
fi
/bin/cat > "$5" <<'JSON'
{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json","selector":{"kind":"test","framework":"junit","test_id":"signupIdentifierDefaultsToEmail","suite":null},"attempts":[{"number":1,"outcome":"passed","started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","message":null}],"counts":{"selected":1,"passed":1,"failed":0,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","attachments":[]}
JSON
"##,
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
        let second_script = root.join("apps/ios/bin/run-xctest");
        fs::create_dir_all(second_script.parent().ok_or("runner parent")?)?;
        let second_bytes = b"#!/bin/sh\n/usr/bin/touch ../second-started\nexit 1\n";
        fs::write(&second_script, second_bytes)?;
        fs::set_permissions(&second_script, fs::Permissions::from_mode(0o700))?;
        git(root, &["init", "-q"])?;
        git(
            root,
            &[
                "remote",
                "add",
                "origin",
                "git@github.com:example/project.git",
            ],
        )?;
        git(root, &["add", "."])?;
        git(
            root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        )?;
        let args = [
            "verify",
            "--unit",
            "account.create.signup.identifier",
            "--target",
            "android",
            "--format",
            "json",
            "--no-progress",
        ];
        let ParseOutcome::Run(parsed) = parse(args)? else {
            return Err("unexpected help".into());
        };
        assert!(
            matches!(execute(parsed, root), Err(error) if matches!(error.downcast_ref::<HostExecutionError>(), Some(HostExecutionError::MissingAuthority)))
        );
        assert!(!root.join(".eqm").exists());
        let ParseOutcome::Run(parsed) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let mut host = fixture_host(
            root,
            "apps/android",
            "runner.android",
            "apps/android/gradlew",
            &fs::read(script)?,
        )?;
        host.trusted_path = Some("/bin:relative".into());
        let ParseOutcome::Run(untrusted) = parse(args)? else {
            return Err("unexpected help".into());
        };
        assert!(
            matches!(execute_with_host(untrusted, root, Some(&host)), Err(error) if matches!(error.downcast_ref::<HostExecutionError>(), Some(HostExecutionError::EnvironmentDenied)))
        );
        assert!(!root.join(".eqm").exists());
        host.trusted_path = Some("/usr/bin:/bin".into());
        let ParseOutcome::Run(offline) = parse(args.into_iter().chain(["--offline"]))? else {
            return Err("unexpected help".into());
        };
        assert!(
            matches!(execute_with_host(offline, root, Some(&host)), Err(error) if error.to_string().contains("network-enforced backend"))
        );
        assert!(!root.join(".eqm").exists());
        let execution = execute_with_host(parsed, root, Some(&host))?;
        assert_eq!(execution.exit_code, 7);
        let results = fs::read_dir(root.join(".eqm/results"))?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(results.len(), 1);
        let bytes = fs::read(results[0].path())?;
        assert!(EvidenceResultDto::from_json(&bytes).is_ok());

        let second = fixture_host(
            root,
            "apps/ios",
            "runner.ios",
            "apps/ios/bin/run-xctest",
            second_bytes,
        )?;
        host.targets.extend(second.targets);
        host.runners.extend(second.runners);
        fs::write(root.join("apps/inject-path-replacement"), [])?;
        let ParseOutcome::Run(batch) = parse([
            "verify",
            "--unit",
            "account.create.signup.identifier",
            "--format",
            "json",
            "--no-progress",
        ])?
        else {
            return Err("unexpected help".into());
        };
        let error = execute_with_host(batch, root, Some(&host))
            .err()
            .ok_or("stale target accepted")?;
        assert!(
            matches!(
                error.downcast_ref::<HostExecutionError>(),
                Some(HostExecutionError::PathDenied)
            ),
            "{error}"
        );
        assert!(root.join("apps/first-replaced").is_file());
        assert!(!root.join("apps/second-started").exists());
        assert!(fs::read_dir(root.join(".eqm/work"))?.next().is_none());
        Ok(())
    }

    #[cfg(unix)]
    fn copy_tree(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let target = destination.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_tree(&entry.path(), &target)?;
            } else {
                fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn git(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
        if Command::new("git")
            .args(arguments)
            .current_dir(root)
            .status()?
            .success()
        {
            Ok(())
        } else {
            Err("Git fixture command failed".into())
        }
    }
}
