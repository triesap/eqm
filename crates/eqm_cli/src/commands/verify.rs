//! Explicit bounded evidence runner execution and immutable result persistence.

use super::{CommandExecution, diff, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{PreparedSession, SessionRequest, prepare};
use chrono::{DateTime, SecondsFormat, Utc};
use eqm_application::host_execution::{HostExecutionError, LocalHostPolicy};
use eqm_domain::{AttemptAggregate, EvidenceKind, Sha256Digest, TrustLevel, UtcInstant};
use eqm_protocol::{
    AttachmentDto, CommandIdentity, EvaluationModeDto, EvidencePayloadDto, EvidenceResultDto,
    EvidenceSelectorDto, FacetStatusDto, InvocationContextDto, ProfileValueDto, ReportEnvelope,
    VerifyResultDto,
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
    if affected && parsed.global.baseline.is_none() {
        return Err("verify --affected requires an exact baseline".into());
    }
    let request = SessionRequest::new(parsed.global, parsed.command.name);
    let session = prepare(&request, start)?;
    if affected {
        let baseline = parsed_baseline(&session, start, &baseline_identity(&request)?)?;
        let _ = baseline.workspace_digest();
    }
    let (selection, obligations) =
        evaluation::derive_with_policy(&session, policy.as_deref(), &profiles, &scenarios)?;
    let selected_profiles = profile_values(&selection)?;
    let mut plan = Vec::new();
    for binding in session
        .finalized()
        .graph()
        .bindings()
        .values()
        .filter(|binding| {
            unit.as_deref()
                .is_none_or(|value| binding.unit().as_str() == value)
                && target
                    .as_deref()
                    .is_none_or(|value| binding.target().as_str() == value)
        })
    {
        for specification in binding
            .evidence()
            .values()
            .filter(|specification| specification.runner().is_some())
        {
            plan.push((binding, specification));
        }
    }
    if dry_run {
        let result = VerifyResultDto {
            kind: CommandIdentity::Verify,
            selection: plan
                .iter()
                .map(|(binding, specification)| format!("{}:{}", binding.id(), specification.id()))
                .collect::<BTreeSet<_>>(),
            evidence_results: BTreeSet::<String>::new(),
            summary: BTreeMap::new(),
        };
        return render(
            &session,
            offline,
            result,
            0,
            evaluation::scope_diagnostics(&obligations)?,
        );
    }
    let mut admitted = Vec::with_capacity(plan.len());
    for (binding, specification) in plan {
        let host = host.ok_or(HostExecutionError::MissingAuthority)?;
        if offline {
            return Err("offline runner execution requires a network-enforced backend".into());
        }
        let runner_id = specification.runner().ok_or("executable runner")?;
        let definitions = session
            .finalized()
            .graph()
            .runners()
            .values()
            .filter(|definition| definition.id() == runner_id)
            .collect::<Vec<_>>();
        if definitions.len() != 1 {
            return Err(format!("runner `{runner_id}` did not resolve uniquely").into());
        }
        let definition = definitions[0];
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
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let ParseOutcome::Run(parsed) =
            parse(["verify", "--dry-run", "--format", "json", "--no-progress"])?
        else {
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
