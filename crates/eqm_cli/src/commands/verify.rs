//! Verification plan presentation and authorized application dispatch.

use super::{CommandExecution, diff, evaluation};
use crate::cli::{GlobalOptions, ParsedCli};
use crate::renderer::OutputPayload;
use crate::session::{PreparedSession, SessionRequest};
use eqm_application::acquisition::{
    LocalPlanApproval, PreparedVerificationPlan, VerificationExecution,
    VerificationExecutionRequest, VerificationScope, execute_verification_plan,
    prepare_affected_verification_plan, prepare_verification_plan,
};
use eqm_application::host_execution::{HostSecretProvider, LocalHostPolicy};
use eqm_domain::{AttemptAggregate, Diagnostic, DiagnosticCode, Severity, UtcInstant};
use eqm_protocol::{
    CanonicalSet, CommandIdentity, DiagnosticDto, EvaluationModeDto, InvocationContextDto,
    ReportEnvelope, ToolVersionDto, VerificationSchemaV2, VerifyAcquisitionDto,
    VerifyAttemptOutcomeDto, VerifyConformanceDto, VerifyConformanceStatusDto,
    VerifyExecutionCommand, VerifyExecutionContextV2Dto, VerifyExecutionReportV2Dto,
    VerifyExecutionResultV2Dto, VerifyResultDto, VerifyTargetConformanceDto, WireUint,
};
use eqm_runner::CancellationToken;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::Path;

#[cfg(test)]
fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    execute_cancellable(parsed, start, &CancellationToken::default())
}

/// Executes selected evidence under the CLI acquisition lifecycle.
pub fn execute_cancellable(
    parsed: ParsedCli,
    start: &Path,
    cancellation: &CancellationToken,
) -> Result<CommandExecution, Box<dyn Error>> {
    execute_authorized(parsed, start, None, None, None, cancellation)
}

#[cfg(test)]
fn execute_with_host(
    parsed: ParsedCli,
    start: &Path,
    host: Option<&LocalHostPolicy>,
    approval: Option<&LocalPlanApproval>,
    secret_provider: Option<&dyn HostSecretProvider>,
) -> Result<CommandExecution, Box<dyn Error>> {
    execute_authorized(
        parsed,
        start,
        host,
        approval,
        secret_provider,
        &CancellationToken::default(),
    )
}

fn execute_authorized(
    parsed: ParsedCli,
    start: &Path,
    host: Option<&LocalHostPolicy>,
    approval: Option<&LocalPlanApproval>,
    secret_provider: Option<&dyn HostSecretProvider>,
    cancellation: &CancellationToken,
) -> Result<CommandExecution, Box<dyn Error>> {
    execute_authorized_with_report(
        parsed,
        start,
        host,
        approval,
        secret_provider,
        cancellation,
        render_execution,
    )
}

fn execute_authorized_with_report(
    parsed: ParsedCli,
    start: &Path,
    host: Option<&LocalHostPolicy>,
    approval: Option<&LocalPlanApproval>,
    secret_provider: Option<&dyn HostSecretProvider>,
    cancellation: &CancellationToken,
    render: impl FnOnce(&VerifyExecutionReportV2Dto, u8) -> Result<CommandExecution, Box<dyn Error>>,
) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let profiles = parsed.global.profiles.clone();
    let scenarios = parsed.global.scenarios.clone();
    let policy = parsed.global.policy.clone();
    let unit = option(&parsed, "--unit").map(str::to_owned);
    let target = option(&parsed, "--target").map(str::to_owned);
    let dry_run = parsed.command.options.contains_key("--dry-run");
    let affected = parsed.command.options.contains_key("--affected");
    let affected_baseline = if affected {
        Some(
            parsed
                .global
                .baseline
                .as_deref()
                .filter(|baseline| diff::is_full_object_id(baseline))
                .ok_or_else(|| {
                    crate::cli::usage("verify --affected requires a full local baseline commit ID")
                })?
                .to_owned(),
        )
    } else {
        None
    };
    let selection =
        evaluation::selection_request_with_scopes(policy.as_deref(), &profiles, &scenarios)?;
    let request = SessionRequest::new(parsed.global, parsed.command.name);
    let preparation = request.application()?;
    let session = eqm_application::session::prepare(&preparation, start)?;
    let scope = VerificationScope {
        selection: &selection,
        unit: unit.as_deref(),
        target: target.as_deref(),
        offline,
    };
    let plan = if let Some(identity) = affected_baseline {
        prepare_affected_verification_plan(&session, &scope, &preparation, &identity.parse()?)?
    } else {
        prepare_verification_plan(&session, &scope)?
    };
    if dry_run {
        return render_preview(&session, &plan, &request.global, cancellation);
    }
    let mut diagnostics = evaluation::scope_diagnostics(plan.obligations())?;
    diagnostics.extend_from_slice(plan.impact_diagnostics());
    let acquired = execute_verification_plan(
        &plan,
        &VerificationExecutionRequest {
            preparation: &preparation,
            start,
            host,
            approval,
            secret_provider,
            cancellation,
        },
    )?;
    execution_report(
        &acquired,
        &plan,
        &session,
        &preparation,
        start,
        offline,
        diagnostics,
    )
    .and_then(|(report, exit_code)| render(&report, exit_code))
    .map_err(|error| acquired.preserve_publications(error))
}

pub(super) fn render_preview(
    session: &PreparedSession,
    plan: &PreparedVerificationPlan<'_>,
    options: &GlobalOptions,
    cancellation: &CancellationToken,
) -> Result<CommandExecution, Box<dyn Error>> {
    let mut diagnostics = evaluation::scope_diagnostics(plan.obligations())?;
    diagnostics.extend_from_slice(plan.impact_diagnostics());
    let preview = plan.preview_cancellable(cancellation)?;
    let exit_code = u8::from(!preview.unresolved.is_empty());
    let heading = if preview.invocations.is_empty() && preview.unresolved.is_empty() {
        "Verification dry run\nNo invocations selected\n".to_owned()
    } else {
        format!(
            "Verification dry run\nResolved invocations {}\nUnresolved invocations {}\n",
            preview.invocations.len(),
            preview.unresolved.len()
        )
    };
    let envelope = ReportEnvelope::new(
        CommandIdentity::Verify,
        Some(session.workspace_digest()),
        context(options.offline, session.evaluation_time())?,
        Some(VerifyResultDto {
            kind: CommandIdentity::Verify,
            selection: plan.selections(),
            evidence_results: BTreeSet::<String>::new(),
            summary: BTreeMap::new(),
            plan: Some(preview),
        }),
        diagnostics.iter().map(DiagnosticDto::from_domain).collect(),
    )?;
    let json = serde_json::from_slice(&crate::renderer::result_bytes(
        &envelope,
        options.legacy_mcp_report,
        eqm_protocol::MAX_REPORT_JSON_BYTES,
    )?)?;
    let human = crate::renderer::bounded_human_json(
        &json,
        &heading,
        options.format,
        eqm_protocol::MAX_REPORT_JSON_BYTES,
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human,
            json,
            sarif: None,
            markdown: None,
        },
        exit_code,
    })
}

fn execution_report(
    acquired: &VerificationExecution,
    plan: &PreparedVerificationPlan<'_>,
    session: &PreparedSession,
    preparation: &eqm_application::SessionRequest,
    start: &Path,
    offline: bool,
    mut diagnostics: Vec<Diagnostic>,
) -> Result<(VerifyExecutionReportV2Dto, u8), Box<dyn Error>> {
    let mut outcomes = BTreeMap::new();
    for publication in &acquired.publications {
        let outcome = match publication.aggregate {
            AttemptAggregate::Satisfied => VerifyAttemptOutcomeDto::Passed,
            AttemptAggregate::Failed => VerifyAttemptOutcomeDto::Failed,
            AttemptAggregate::Unstable => VerifyAttemptOutcomeDto::Unstable,
            AttemptAggregate::Missing => VerifyAttemptOutcomeDto::Missing,
            AttemptAggregate::Unknown => VerifyAttemptOutcomeDto::Unknown,
        };
        *outcomes.entry(outcome).or_insert(0) += 1;
    }
    let (conformance, evaluation_time) = if acquired.cancelled {
        diagnostics.push(super::acquisition_cancelled()?);
        (
            VerifyConformanceDto {
                status: VerifyConformanceStatusDto::NotEvaluated,
                targets: BTreeMap::new(),
            },
            None,
        )
    } else {
        let assessment = evaluate_after_acquisition(plan, preparation, start);
        match assessment {
            Ok((conformance, time)) => (conformance, Some(time)),
            Err(_) => {
                diagnostics.push(Diagnostic::new(
                    DiagnosticCode::from_number(502).ok_or("diagnostic code")?,
                    Severity::Error,
                    "Development policy evaluation is unavailable after evidence publication.",
                    None, Vec::new(),
                    Some("Run check against the current workspace to diagnose the evaluation failure.".into()),
                )?);
                (
                    VerifyConformanceDto {
                        status: VerifyConformanceStatusDto::Unavailable,
                        targets: BTreeMap::new(),
                    },
                    None,
                )
            }
        }
    };
    let selection = plan.selections();
    let acquisition_failed = acquired.publications.len() != selection.len()
        || outcomes
            .keys()
            .any(|outcome| *outcome != VerifyAttemptOutcomeDto::Passed);
    let trust_failed = acquired
        .publications
        .iter()
        .any(|result| result.insufficient_trust);
    let exit_code = if acquired.cancelled {
        super::ACQUISITION_CANCELLED_EXIT
    } else if conformance.status == VerifyConformanceStatusDto::Unavailable {
        5
    } else if trust_failed {
        7
    } else {
        u8::from(
            acquisition_failed
                || !matches!(
                    conformance.status,
                    VerifyConformanceStatusDto::Conformant
                        | VerifyConformanceStatusDto::ConditionallyConformant
                ),
        )
    };
    let report = VerifyExecutionReportV2Dto {
        schema: VerificationSchemaV2,
        tool_version: ToolVersionDto,
        command: VerifyExecutionCommand::Verify,
        workspace_digest: session.workspace_digest().to_string(),
        context: VerifyExecutionContextV2Dto {
            offline,
            evaluated_at: evaluation_time,
        },
        result: VerifyExecutionResultV2Dto {
            acquisition: VerifyAcquisitionDto {
                selected: WireUint::new(u64::try_from(selection.len())?),
                published: WireUint::new(u64::try_from(acquired.publications.len())?),
                cancelled: acquired.cancelled,
                outcomes: outcomes
                    .into_iter()
                    .map(|(outcome, count)| (outcome, WireUint::new(count)))
                    .collect(),
            },
            selection: CanonicalSet::from_members(selection.into_iter().collect())?,
            evidence_results: CanonicalSet::from_members(
                acquired
                    .publications
                    .iter()
                    .map(|publication| publication.digest.to_string())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            )?,
            conformance,
        },
        diagnostics: diagnostics.iter().map(DiagnosticDto::from_domain).collect(),
    };
    Ok((report, exit_code))
}

fn evaluate_after_acquisition(
    plan: &PreparedVerificationPlan<'_>,
    preparation: &eqm_application::SessionRequest,
    start: &Path,
) -> Result<(VerifyConformanceDto, eqm_protocol::v2::CanonicalInstant), Box<dyn Error>> {
    let time = eqm_application::host_evaluation_second()?;
    let request = eqm_application::SessionRequest::new(preparation.config().cloned(), time);
    let refreshed = eqm_application::session::prepare(&request, start)?;
    Ok((
        assess_conformance(plan, &refreshed)?,
        eqm_protocol::v2::CanonicalInstant::new(time.to_string().parse()?),
    ))
}

fn assess_conformance(
    plan: &PreparedVerificationPlan<'_>,
    session: &PreparedSession,
) -> Result<VerifyConformanceDto, Box<dyn Error>> {
    use VerifyTargetConformanceDto::{ConditionallyConformant, Conformant, Nonconformant};
    use eqm_engine::TargetConformance;

    let evaluated = plan.evaluate_policy(session)?;
    let resolution = evaluated.conformance().resolution();
    let mut targets = evaluated
        .conformance()
        .targets()
        .iter()
        .map(|(target, report)| {
            let status = match report.status() {
                TargetConformance::Conformant => Conformant,
                TargetConformance::ConditionallyConformant => ConditionallyConformant,
                TargetConformance::Nonconformant => Nonconformant,
            };
            (target.to_string(), status)
        })
        .collect::<BTreeMap<_, _>>();
    if resolution.universe().coordinates().is_empty()
        && targets.values().all(|status| *status != Nonconformant)
    {
        targets.clear();
    }
    Ok(VerifyConformanceDto::evaluated(targets))
}

fn render_execution(
    report: &VerifyExecutionReportV2Dto,
    exit_code: u8,
) -> Result<CommandExecution, Box<dyn Error>> {
    use VerifyConformanceStatusDto::*;
    use std::fmt::Write as _;
    let result = &report.result;
    let acquisition = &result.acquisition;
    let assessment = match result.conformance.status {
        Conformant => "conformant",
        ConditionallyConformant => "conditionally conformant",
        Nonconformant => "nonconformant",
        NotEvaluated => "not evaluated",
        Unavailable => "unavailable",
    };
    let execution = if acquisition.cancelled {
        "cancelled"
    } else {
        "completed"
    };
    let mut human = format!(
        "Verification acquisition {execution}\nSelected invocations {}\nPublished results {}\nDevelopment policy conformance {assessment}",
        acquisition.selected.get(),
        acquisition.published.get()
    );
    for (outcome, count) in &acquisition.outcomes {
        write!(human, "\n{outcome:?} {}", count.get())?;
    }
    if !result.evidence_results.is_empty() {
        human.push_str("\nCommitted evidence");
        for digest in result.evidence_results.iter() {
            write!(human, "\n{digest}")?;
        }
    }
    Ok(CommandExecution {
        payload: OutputPayload {
            human,
            json: serde_json::from_slice(&report.to_json()?)?,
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

fn context(
    offline: bool,
    evaluated_at: UtcInstant,
) -> Result<InvocationContextDto<(), ()>, Box<dyn Error>> {
    Ok(InvocationContextDto::new(
        EvaluationModeDto::Development,
        Vec::new(),
        None,
        None,
        offline,
        evaluated_at,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ParseOutcome, parse};

    type LegacyVerifyReport =
        ReportEnvelope<VerifyResultDto<BTreeSet<String>, BTreeSet<String>>, (), ()>;
    use eqm_application::acquisition::{
        AcquisitionBackend, AcquisitionError, AcquisitionTerminal, dispatch_acquisition,
    };
    use eqm_application::host_execution::HostExecutionError;
    use eqm_domain::{PlanId, Sha256Digest};
    use eqm_manifest::confined::ConfinedReadError;
    use eqm_protocol::{AcquisitionPreviewDto, EvidenceResultDto};
    use eqm_runner::MAX_RESULT_BYTES;
    use eqm_runner::{InvocationBindings, LocalExecutionContext, TestResultReadError};
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    mod lifecycle_golden;

    fn digest_id_segments(digest: Sha256Digest) -> String {
        let rendered = digest.to_string();
        let (first, second) = rendered.trim_start_matches("sha256:").split_at(32);
        format!("d{first}.d{second}")
    }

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
        let ParseOutcome::Run(human) = parse(["verify", "--dry-run", "--no-progress"])? else {
            return Err("human dry-run fixture request".into());
        };
        let human = execute(human, root)?.payload.human;
        let human_json = human
            .strip_prefix(
                "Verification dry run\nResolved invocations 2\nUnresolved invocations 0\n",
            )
            .ok_or("human preview heading")?;
        let human: serde_json::Value = serde_json::from_str(human_json)?;
        assert_eq!(human["result"], execution.payload.json["result"]);
        assert_eq!(human["diagnostics"], execution.payload.json["diagnostics"]);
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
    fn dry_run_distinguishes_empty_selections_and_requires_an_affected_baseline()
    -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        for (option, message) in [
            ("--target", "verify selected an unknown target"),
            ("--unit", "verify selected an unknown unit"),
        ] {
            let ParseOutcome::Run(unknown) = parse([
                "--policy",
                "policy.unknown",
                "verify",
                "--dry-run",
                option,
                "unknown",
            ])?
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
            empty.payload.json["schema"],
            eqm_protocol::COMMAND_RESULT_SCHEMA_V2.to_string()
        );
        let dry_bytes = serde_json::to_vec(&empty.payload.json)?;
        assert!(LegacyVerifyReport::from_json(&dry_bytes).is_err());
        assert!(VerifyExecutionReportV2Dto::from_json(&dry_bytes).is_err());
        assert_eq!(
            empty.payload.json["result"]["plan"]["invocations"],
            serde_json::json!([])
        );
        assert!(empty.payload.json["result"]["plan"]["plan_digest"].is_string());
        assert!(
            empty
                .payload
                .human
                .starts_with("Verification dry run\nNo invocations selected\n")
        );
        let ParseOutcome::Run(empty) = parse(["verify", "--unit", "account.create.signup.otp"])?
        else {
            return Err("unexpected help".into());
        };
        let error = execute(empty, repository.path())
            .err()
            .ok_or("empty verification executed")?;
        assert_eq!(
            error.downcast_ref::<AcquisitionError>(),
            Some(&AcquisitionError::EmptySelection)
        );

        let ParseOutcome::Run(affected) = parse(["verify", "--dry-run", "--affected"])? else {
            return Err("unexpected help".into());
        };
        assert_eq!(
            execute(affected, &repository.path().join("unavailable"))
                .err()
                .map(|error| error.to_string()),
            Some("verify --affected requires a full local baseline commit ID".to_owned())
        );
        assert!(!repository.path().join(".eqm").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn affected_verification_narrows_invocations_and_binds_commit_and_fallback()
    -> Result<(), Box<dyn Error>> {
        use eqm_domain::{EnvironmentName, RunnerId, SecretProviderRef};

        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        write_fixture_verification_programs(root)?;
        let secret_name = EnvironmentName::new("EQM_S181_FIXTURE")?;
        let secret_reference = SecretProviderRef::new("secret://fixture/affected_plan")?;
        let runner_path = root.join("eqm/runners/runner.android.toml");
        let runner = fs::read_to_string(&runner_path)?;
        fs::write(
            &runner_path,
            format!(
                "{runner}\n[[secrets]]\nname = \"{}\"\nprovider = \"{}\"\n",
                secret_name.as_str(),
                secret_reference.as_str(),
            ),
        )?;
        fs::write(root.join("apps/android/old.kt"), b"tracked source")?;
        initialize_fixture_git(root)?;
        fs::write(root.join(".git/info/exclude"), "/apps/android/ignored.kt\n")?;
        let baseline = fixture_git_head(root)?;
        let preview = |baseline: &str| -> Result<CommandExecution, Box<dyn Error>> {
            let ParseOutcome::Run(parsed) = parse([
                "verify",
                "--affected",
                "--dry-run",
                "--baseline",
                baseline,
                "--format",
                "json",
            ])?
            else {
                return Err("unexpected help".into());
            };
            execute(parsed, root)
        };
        let unchanged = preview(&baseline)?;
        assert_eq!(unchanged.exit_code, 0);
        assert_eq!(
            unchanged.payload.json["result"]["plan"]["invocations"],
            serde_json::json!([])
        );
        let ignored = root.join("apps/android/ignored.kt");
        fs::write(&ignored, b"ignored product input")?;
        let ignored_preview = preview(&baseline)?;
        assert_eq!(
            ignored_preview.payload.json["result"]["selection"],
            serde_json::json!(["binding.android.auth_signup:identifier_behavior"])
        );
        fs::remove_file(&ignored)?;

        fs::write(root.join("apps/android/Changed.kt"), b"known source change")?;
        let narrow = preview(&baseline)?;
        assert_eq!(narrow.exit_code, 0);
        let plan = &narrow.payload.json["result"]["plan"];
        let invocations = plan["invocations"]
            .as_array()
            .ok_or("affected invocations")?;
        assert_eq!(invocations.len(), 1, "{plan}");
        assert_eq!(
            invocations[0]["selection"],
            "binding.android.auth_signup:identifier_behavior"
        );
        let digest = plan["plan_digest"]
            .as_str()
            .ok_or("affected approval digest")?;

        git(
            root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "second exact baseline",
            ],
        )?;
        let other = fixture_git_head(root)?;
        assert_ne!(other, baseline);
        let second = preview(&other)?;
        assert_eq!(
            second.payload.json["result"]["selection"],
            narrow.payload.json["result"]["selection"]
        );
        assert_ne!(second.payload.json["result"]["plan"]["plan_digest"], digest);

        fs::write(root.join("unmapped-source.txt"), b"unknown owner")?;
        let fallback = preview(&baseline)?;
        assert_eq!(fallback.exit_code, 0);
        let full = &fallback.payload.json["result"]["plan"];
        assert_eq!(
            full["invocations"]
                .as_array()
                .ok_or("fallback invocations")?
                .len(),
            2
        );
        assert_ne!(full["plan_digest"], digest);
        let diagnostics = fallback.payload.json["diagnostics"]
            .as_array()
            .ok_or("diagnostics")?;
        assert!(diagnostics.iter().any(|value| value["code"] == "EQM-E0504"));
        assert!(diagnostics.iter().any(|value| value["code"] == "EQM-E0505"));
        fs::remove_file(root.join("unmapped-source.txt"))?;
        fs::remove_file(root.join("apps/android/old.kt"))?;
        let deleted = preview(&baseline)?;
        assert_eq!(
            deleted.payload.json["result"]["plan"]["invocations"]
                .as_array()
                .ok_or("deletion fallback invocations")?
                .len(),
            2
        );
        assert!(
            deleted.payload.json["diagnostics"]
                .to_string()
                .contains("Git reported a deletion")
        );
        fs::write(root.join("apps/android/old.kt"), b"tracked source")?;

        let absent = "0123456789abcdef0123456789abcdef01234567";
        assert!(preview(absent).is_err());
        git(
            root,
            &["update-ref", &format!("refs/tags/{absent}"), &baseline],
        )?;
        assert!(preview(absent).is_err());
        git(
            root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "tag",
                "-am",
                "fixture tag",
                "annotated-baseline",
                &baseline,
            ],
        )?;
        assert!(preview(&fixture_git_object(root, "refs/tags/annotated-baseline")?).is_err());
        assert!(!root.join(".eqm").exists());
        assert!(!root.join("apps/android/launched").exists());
        assert!(!root.join("apps/ios/launched").exists());

        let mut host = fixture_host(
            root,
            "apps/android",
            "runner.android",
            "apps/android/gradlew",
            &fs::read(root.join("apps/android/gradlew"))?,
        )?;
        host.secret_references.insert(
            RunnerId::new("runner.android")?,
            BTreeMap::from([(secret_name, secret_reference.clone())]),
        );
        let approval = fixture_approval(
            ["verify", "--affected", "--baseline", &baseline],
            root,
            &host,
        )?;
        let run = |commit: &str| -> Result<CommandExecution, Box<dyn Error>> {
            let ParseOutcome::Run(parsed) = parse(["verify", "--affected", "--baseline", commit])?
            else {
                return Err("unexpected help".into());
            };
            execute_with_host(parsed, root, Some(&host), Some(&approval), None)
        };
        let rejected = run(&other)
            .err()
            .ok_or("another baseline accepted the old approval")?;
        assert_eq!(
            rejected.downcast_ref::<AcquisitionError>(),
            Some(&AcquisitionError::Unauthorized)
        );
        let preparation =
            SessionRequest::new(GlobalOptions::default(), crate::cli::CommandName::Verify)
                .application()?;
        let session = eqm_application::session::prepare(&preparation, root)?;
        let selection = evaluation::selection_request_with_scopes(None, &[], &[])?;
        let prepared = prepare_affected_verification_plan(
            &session,
            &VerificationScope {
                selection: &selection,
                unit: None,
                target: None,
                offline: false,
            },
            &preparation,
            &baseline.parse()?,
        )?;
        approval.verify(&host, &prepared.preview()?)?;
        fs::write(&ignored, b"ignored product input")?;
        let rejected = run(&baseline)
            .err()
            .ok_or("ignored input accepted the old approval")?;
        assert_eq!(
            rejected.downcast_ref::<AcquisitionError>(),
            Some(&AcquisitionError::Unauthorized)
        );
        fs::remove_file(&ignored)?;
        git(root, &["add", "apps/android/Changed.kt"])?;
        let staged = preview(&baseline)?;
        assert_eq!(
            staged.payload.json["result"]["selection"],
            narrow.payload.json["result"]["selection"]
        );
        let rejected = run(&baseline)
            .err()
            .ok_or("changed Git history accepted the old approval")?;
        assert_eq!(
            rejected.downcast_ref::<AcquisitionError>(),
            Some(&AcquisitionError::Unauthorized)
        );
        struct TrackingSecrets {
            reference: SecretProviderRef,
            calls: std::cell::Cell<u32>,
        }
        impl HostSecretProvider for TrackingSecrets {
            fn resolve(&self, reference: &SecretProviderRef) -> Option<Box<str>> {
                assert_eq!(reference, &self.reference);
                self.calls.set(self.calls.get() + 1);
                Some("synthetic-fixture-value".into())
            }
        }
        let secrets = TrackingSecrets {
            reference: secret_reference,
            calls: std::cell::Cell::new(0),
        };
        let stale = execute_verification_plan(
            &prepared,
            &VerificationExecutionRequest {
                preparation: &preparation,
                start: root,
                host: Some(&host),
                approval: Some(&approval),
                secret_provider: Some(&secrets),
                cancellation: &CancellationToken::default(),
            },
        );
        let rejected = stale
            .err()
            .ok_or("prepared plan accepted changed Git history")?;
        assert_eq!(
            rejected.downcast_ref::<AcquisitionError>(),
            Some(&AcquisitionError::Unauthorized)
        );
        assert_eq!(secrets.calls.get(), 0);
        assert!(!root.join("apps/android/launched").exists());
        assert!(!root.join(".eqm").exists());
        let approval = fixture_approval(
            ["verify", "--affected", "--baseline", &baseline],
            root,
            &host,
        )?;
        let ParseOutcome::Run(parsed) = parse(["verify", "--affected", "--baseline", &baseline])?
        else {
            return Err("unexpected help".into());
        };
        let worker = execute_with_host(parsed, root, Some(&host), Some(&approval), Some(&secrets))
            .err()
            .ok_or("fixture worker unexpectedly succeeded")?;
        assert_eq!(
            worker
                .downcast_ref::<eqm_application::acquisition::VerificationWorkerError>()
                .map(eqm_application::acquisition::VerificationWorkerError::outcome),
            Some(eqm_runner::ExecutionOutcome::Failed(Some(99)))
        );
        assert_eq!(secrets.calls.get(), 1);
        assert!(root.join("apps/android/launched").is_file());
        assert!(!root.join("apps/ios/launched").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn affected_verification_preserves_grouped_and_unresolved_work() -> Result<(), Box<dyn Error>> {
        for scope in ["end_to_end", "shared_provider"] {
            let repository = crate::test_support::example_repository()?;
            let root = repository.path();
            write_fixture_verification_programs(root)?;

            let config = root.join("eqm.toml");
            let with_provider = fs::read_to_string(&config)?
                .replace(
                    "[targets.android]\n",
                    "[targets.android]\nproviders = [\"provider.fixture\"]\n",
                )
                .replace(
                    "[targets.ios]\n",
                    "[targets.ios]\nproviders = [\"provider.fixture\"]\n",
                );
            fs::write(config, with_provider)?;
            fs::write(
                root.join("eqm/contracts/provider.fixture.toml"),
                r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/provider.schema.json"
id = "provider.fixture"
configuration_digest = "sha256:071ca2227754705837aa3ef9748ed59e9f8a015fd765c42f391a4cbc271c6d5e"
owners = ["owner://team/providers"]
"#,
            )?;
            let identifier = root.join("eqm/contracts/auth.signup.identifier.toml");
            let mut contract = fs::read_to_string(&identifier)?
                .replace("scope = \"each_target\"", &format!("scope = \"{scope}\""));
            if scope == "shared_provider" {
                contract.push_str("\nprovider = \"provider.fixture\"\n");
            }
            fs::write(identifier, contract)?;
            if scope == "end_to_end" {
                fs::write(
                    root.join("eqm/contracts/scenario.fixture.toml"),
                    r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/scenario.schema.json"
id = "signup.fixture"
revision = 1

[[participants]]
id = "android"
role = "edge"
[participants.subject]
target = "android"

[[participants]]
id = "ios"
role = "edge"
[participants.subject]
target = "ios"

[[participants]]
id = "mailer"
role = "provider"
[participants.subject]
provider = "provider.fixture"
"#,
                )?;
            }
            initialize_fixture_git(root)?;
            let commit = fixture_git_head(root)?.parse()?;
            fs::write(root.join("apps/android/Changed.kt"), b"known source change")?;
            let request =
                SessionRequest::new(GlobalOptions::default(), crate::cli::CommandName::Verify)
                    .application()?;
            let current = eqm_application::session::prepare(&request, root)?;
            let selections = if scope == "end_to_end" {
                vec!["account.create.signup.identifier#email_default=signup.fixture@1".to_owned()]
            } else {
                Vec::new()
            };
            let check =
                |scenarios: &[String], reason_expected: bool| -> Result<(), Box<dyn Error>> {
                    let selection =
                        evaluation::selection_request_with_scopes(None, &[], scenarios)?;
                    let options = VerificationScope {
                        selection: &selection,
                        unit: None,
                        target: None,
                        offline: false,
                    };
                    let ordinary = prepare_verification_plan(&current, &options)?;
                    let affected =
                        prepare_affected_verification_plan(&current, &options, &request, &commit)?;
                    assert_eq!(affected.obligations(), ordinary.obligations());
                    assert_eq!(affected.selections(), ordinary.selections());
                    assert_eq!(affected.selections().len(), 2);
                    let fallback = affected.impact_diagnostics().iter().any(|diagnostic| {
                        diagnostic
                            .message()
                            .contains("required coordinate is unresolved")
                    });
                    assert_eq!(fallback, reason_expected);
                    if !reason_expected {
                        use eqm_engine::ScopeSubject;
                        assert!(affected.obligations().obligations.keys().any(|key| {
                            key.requirement.as_str()
                                == "account.create.signup.identifier#email_default"
                                && matches!(
                                    (scope, &key.subject),
                                    ("end_to_end", ScopeSubject::Scenario(_))
                                        | ("shared_provider", ScopeSubject::CheckedProvider(_))
                                )
                        }));
                        assert!(
                            affected
                                .impact_diagnostics()
                                .iter()
                                .all(|diagnostic| { diagnostic.code().number() != 504 })
                        );
                    }
                    assert!(affected.impact_diagnostics().iter().any(|diagnostic| {
                        diagnostic.message().contains("selected 2 invocations")
                    }));
                    Ok(())
                };
            check(&selections, false)?;
            if scope == "end_to_end" {
                check(&[], true)?;
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn write_fixture_verification_programs(root: &Path) -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        for path in ["apps/android/gradlew", "apps/ios/bin/run-xctest"] {
            let executable = root.join(path);
            fs::create_dir_all(executable.parent().ok_or("fixture program parent")?)?;
            fs::write(
                &executable,
                b"#!/bin/sh\n/usr/bin/touch launched\nexit 99\n",
            )?;
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn fixture_git_head(root: &Path) -> Result<String, Box<dyn Error>> {
        fixture_git_object(root, "HEAD")
    }

    #[cfg(unix)]
    fn fixture_git_object(root: &Path, reference: &str) -> Result<String, Box<dyn Error>> {
        let output = Command::new("git")
            .args(["rev-parse", "--verify", reference])
            .current_dir(root)
            .output()?;
        assert!(output.status.success());
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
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
        let metadata_cwd = run(runner.replace("{target_root}", ".git"))?;
        assert_eq!(metadata_cwd.exit_code, 1);
        assert!(metadata_cwd.payload.json["result"]["plan"]["plan_digest"].is_null());
        assert_eq!(
            metadata_cwd.payload.json["result"]["plan"]["unresolved"][0]["reason"],
            "working directory is unavailable or outside its workspace path"
        );
        let result_cwd = run(runner.replace("{target_root}", "{result_path}"))?;
        assert_eq!(result_cwd.exit_code, 0);
        assert_eq!(
            result_cwd.payload.json["result"]["plan"]["invocations"][0]["cwd"],
            destination
        );

        let duplicate_selector = run(runner.replace(
            "\"{selector_json}\"",
            "\"{selector_json}\", \"{selector_json}\"",
        ))?;
        assert_eq!(duplicate_selector.exit_code, 1);
        let unresolved = &duplicate_selector.payload.json["result"]["plan"];
        assert_eq!(unresolved["invocations"], serde_json::json!([]));
        assert!(unresolved["plan_digest"].is_null());
        assert_eq!(
            unresolved["unresolved"][0]["reason"],
            "selector or typed arguments cannot be resolved"
        );
        assert!(!root.join(".eqm").exists());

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
            protection: eqm_application::host_execution::WorkerProtection::Development,
            development_git: PathBuf::from("/usr/bin/git").canonicalize()?,
            workspace: root.canonicalize()?,
            targets: BTreeSet::from([RepoPath::new(target)?]),
            runners: BTreeMap::from([(id, authority)]),
            environment: BTreeSet::from([EnvironmentName::new("PATH")?]),
            secret_references: BTreeMap::new(),
            trusted_path: Some("/usr/bin:/bin".into()),
            allow_ambient_user_access: true,
            allow_ambient_network: true,
        })
    }

    #[cfg(unix)]
    fn fixture_approval<'a>(
        args: impl IntoIterator<Item = &'a str>,
        root: &Path,
        host: &LocalHostPolicy,
    ) -> Result<LocalPlanApproval, Box<dyn Error>> {
        let ParseOutcome::Run(parsed) = parse(args.into_iter().chain(["--dry-run"]))? else {
            return Err("unexpected help".into());
        };
        let preview = execute(parsed, root)?;
        let digest = preview.payload.json["result"]["plan"]["plan_digest"]
            .as_str()
            .ok_or("fixture preview is unresolved")?
            .parse()?;
        Ok(LocalPlanApproval::new(
            eqm_application::acquisition::AcquisitionRequest::new(digest),
            host,
        ))
    }

    #[cfg(unix)]
    #[test]
    fn reviewed_host_environment_and_secrets_are_explicit() -> Result<(), Box<dyn Error>> {
        use eqm_domain::{EnvironmentName, RunnerId, SecretProviderRef};
        use std::cell::Cell;
        use std::os::unix::fs::PermissionsExt as _;

        const AMBIENT: &str = "EQM_S103_AMBIENT_MARKER";
        const CREDENTIAL: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        if std::env::var_os(AMBIENT).is_none() {
            let module = module_path!().split_once("::").ok_or("test module")?.1;
            let test = format!("{module}::reviewed_host_environment_and_secrets_are_explicit");
            let child = Command::new(std::env::current_exe()?)
                .args(["--exact", &test])
                .env(AMBIENT, "present-in-parent")
                .env("EQM_S103_TOKEN", "ambient-token")
                .output()?;
            assert!(
                child.status.success(),
                "{}",
                String::from_utf8_lossy(&child.stdout)
            );
            assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
            return Ok(());
        }

        struct FixtureProvider {
            reference: SecretProviderRef,
            calls: Cell<usize>,
            value: Option<&'static str>,
        }
        impl HostSecretProvider for FixtureProvider {
            fn resolve(&self, reference: &SecretProviderRef) -> Option<Box<str>> {
                assert_eq!(reference, &self.reference);
                self.calls.set(self.calls.get() + 1);
                self.value.map(Box::from)
            }
        }

        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let runner_path = root.join("eqm/runners/runner.android.toml");
        let base = fs::read_to_string(&runner_path)?;
        let reference = SecretProviderRef::new("secret://fixture/eqm_token")?;
        let path = "/eqm-fixture/native-tools:/usr/bin";
        let configuration = format!(
            r#"{base}
[[environment]]
name = "TZ"
source = "utc_timezone"

[[secrets]]
name = "EQM_S103_TOKEN"
provider = "{reference}"
"#,
            reference = reference.as_str()
        );
        fs::write(&runner_path, &configuration)?;
        let program = "apps/android/gradlew";
        fs::create_dir_all(root.join("apps/android"))?;
        let bytes = br##"#!/bin/sh
[ -z "${EQM_S103_AMBIENT_MARKER+x}" ] || exit 71
[ "$PATH" = /eqm-fixture/native-tools:/usr/bin ] || exit 72
[ "$TZ" = UTC ] || exit 73
[ "$EQM_S103_TOKEN" = 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef ] || exit 74
printf '%s' "$EQM_S103_TOKEN"
printf '%s' "$EQM_S103_TOKEN" >&2
if [ -f malformed-secret ]; then
    printf '{"%s' "$EQM_S103_TOKEN" > "$5"
    exit 0
fi
message=null
attachments='[]'
if [ -f leak-message ]; then
    message='"\u0030123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"'
fi
if [ -f leak-digest ]; then
    attachments='[{"name":"fixture.txt","media_type":"text/plain","digest":"sha256:'"$EQM_S103_TOKEN"'","size":1}]'
fi
/bin/cat > "$5" <<JSON
{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json","selector":{"kind":"test","framework":"junit","test_id":"signupIdentifierDefaultsToEmail","suite":null},"attempts":[{"number":1,"outcome":"passed","started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","message":$message}],"counts":{"selected":1,"passed":1,"failed":0,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","attachments":$attachments}
JSON
"##;
        fs::write(root.join(program), bytes)?;
        fs::set_permissions(root.join(program), fs::Permissions::from_mode(0o700))?;
        initialize_fixture_git(root)?;

        let runner = RunnerId::new("runner.android")?;
        let token = EnvironmentName::new("EQM_S103_TOKEN")?;
        let mut host = fixture_host(root, "apps/android", runner.as_str(), program, bytes)?;
        host.trusted_path = Some(path.into());
        host.secret_references.insert(
            runner.clone(),
            BTreeMap::from([(token.clone(), reference.clone())]),
        );
        let args = [
            "verify",
            "--target",
            "android",
            "--format",
            "json",
            "--no-progress",
        ];
        let parsed = |dry_run: bool| -> Result<_, Box<dyn Error>> {
            let ParseOutcome::Run(parsed) =
                parse(args.into_iter().chain(dry_run.then_some("--dry-run")))?
            else {
                return Err("unexpected help".into());
            };
            Ok(parsed)
        };
        let provider = FixtureProvider {
            reference: reference.clone(),
            calls: Cell::new(0),
            value: Some(CREDENTIAL),
        };
        let preview = execute_with_host(parsed(true)?, root, Some(&host), None, Some(&provider))?;
        assert_eq!(preview.exit_code, 0);
        let rendered = crate::renderer::render(&preview.payload, crate::cli::OutputFormat::Json)?;
        let preview_json = std::str::from_utf8(rendered.bytes())?;
        assert!(preview_json.contains(reference.as_str()));
        assert!(!preview_json.contains(CREDENTIAL));
        let mut human_request = parsed(true)?;
        human_request.global.format = crate::cli::OutputFormat::Human;
        let human = execute_with_host(human_request, root, Some(&host), None, Some(&provider))?;
        assert_eq!(human.exit_code, 0);
        assert!(human.payload.human.contains(reference.as_str()));
        assert!(!human.payload.human.contains(CREDENTIAL));
        assert_eq!(provider.calls.get(), 0);
        let denied = |host: &LocalHostPolicy,
                      approval: Option<&LocalPlanApproval>,
                      provider: Option<&dyn HostSecretProvider>,
                      expected: HostExecutionError|
         -> Result<(), Box<dyn Error>> {
            let error = execute_with_host(parsed(false)?, root, Some(host), approval, provider)
                .err()
                .ok_or("disallowed worker ran")?;
            assert_eq!(error.downcast_ref::<HostExecutionError>(), Some(&expected));
            assert!(!root.join(".eqm").exists());
            Ok(())
        };
        denied(
            &host,
            None,
            Some(&provider),
            HostExecutionError::EnvironmentDenied,
        )?;
        host.environment.insert(EnvironmentName::new("TZ")?);
        let approval = fixture_approval(args, root, &host)?;
        let request = parsed(false)?;
        let request = SessionRequest::new(request.global, request.command.name);
        let preparation = request.application()?;
        let session = eqm_application::session::prepare(&preparation, root)?;
        let selection = evaluation::selection_request_with_scopes(None, &[], &[])?;
        let plan = prepare_verification_plan(
            &session,
            &VerificationScope {
                selection: &selection,
                unit: None,
                target: Some("android"),
                offline: false,
            },
        )?;
        assert_eq!(
            plan.preview()?.plan_digest.as_deref(),
            Some(approval.plan_digest().to_string().as_str())
        );
        let changed = configuration.replace(
            "source = \"utc_timezone\"",
            "source = \"literal\"\nvalue = \"UTC\"",
        );
        fs::write(&runner_path, changed)?;
        let stale = execute_verification_plan(
            &plan,
            &VerificationExecutionRequest {
                preparation: &preparation,
                start: root,
                host: Some(&host),
                approval: Some(&approval),
                secret_provider: Some(&provider),
                cancellation: &CancellationToken::default(),
            },
        )
        .err()
        .ok_or("stale verification plan ran")?;
        assert_eq!(
            stale.downcast_ref::<AcquisitionError>(),
            Some(&AcquisitionError::Unauthorized),
            "{stale}"
        );
        assert_eq!(provider.calls.get(), 0);
        assert!(!root.join(".eqm").exists());
        fs::write(&runner_path, &configuration)?;
        let mut other_host = host.clone();
        other_host.secret_references.insert(
            runner,
            BTreeMap::from([(token, SecretProviderRef::new("secret://fixture/other")?)]),
        );
        denied(
            &other_host,
            Some(&approval),
            Some(&provider),
            HostExecutionError::SecretDenied,
        )?;
        let error = execute_with_host(parsed(false)?, root, Some(&host), None, Some(&provider))
            .err()
            .ok_or("unapproved worker ran")?;
        assert_eq!(
            error.downcast_ref::<AcquisitionError>(),
            Some(&AcquisitionError::Unauthorized)
        );
        denied(
            &host,
            Some(&approval),
            None,
            HostExecutionError::SecretProviderUnavailable,
        )?;
        assert_eq!(provider.calls.get(), 0);
        let missing = FixtureProvider {
            reference,
            calls: Cell::new(0),
            value: None,
        };
        denied(
            &host,
            Some(&approval),
            Some(&missing),
            HostExecutionError::SecretUnavailable,
        )?;
        assert_eq!(missing.calls.get(), 1);
        let execution = execute_with_host(
            parsed(false)?,
            root,
            Some(&host),
            Some(&approval),
            Some(&provider),
        )?;
        assert_eq!(provider.calls.get(), 1);
        assert_eq!(execution.exit_code, 7);
        assert!(!execution.payload.human.contains(CREDENTIAL));
        assert!(!execution.payload.json.to_string().contains(CREDENTIAL));
        let results = fs::read_dir(root.join(".eqm/results"))?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(results.len(), 1);
        let persisted = fs::read_to_string(results[0].path())?;
        assert!(!persisted.contains(CREDENTIAL));

        for trigger in ["leak-message", "leak-digest"] {
            let marker = root.join("apps/android").join(trigger);
            fs::write(&marker, [])?;
            let error = execute_with_host(
                parsed(false)?,
                root,
                Some(&host),
                Some(&approval),
                Some(&provider),
            )
            .err()
            .ok_or("secret-bearing result was accepted")?;
            assert_eq!(
                error.to_string(),
                "runner result contains a configured secret"
            );
            fs::remove_file(marker)?;
        }
        let malformed = root.join("apps/android/malformed-secret");
        fs::write(&malformed, [])?;
        let error = execute_with_host(
            parsed(false)?,
            root,
            Some(&host),
            Some(&approval),
            Some(&provider),
        )
        .err()
        .ok_or("malformed secret-bearing result was accepted")?;
        assert_eq!(
            error.downcast_ref::<eqm_runner::OutputRedactionError>(),
            Some(&eqm_runner::OutputRedactionError::InvalidResult)
        );
        assert!(!format!("{error:?} {error}").contains(CREDENTIAL));
        assert!(error.source().is_none());
        fs::remove_file(malformed)?;
        assert_eq!(fs::read_to_string(results[0].path())?, persisted);
        assert_eq!(fs::read_dir(root.join(".eqm/results"))?.count(), 1);
        let work = root.join(".eqm/work/binding.android.auth_signup/identifier_behavior");
        let retired = fs::read_dir(work)?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(retired.len(), 4);
        assert!(
            retired
                .iter()
                .all(|file| fs::read(file.path()).is_ok_and(|bytes| bytes.is_empty()))
        );
        Ok(())
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn approved_worker_results_reject_replacements_and_unusable_payloads()
    -> Result<(), Box<dyn Error>> {
        use eqm_application::storage::sqlite::{RunState, StoreEvidenceIndex};
        use eqm_application::storage::{StoreLocation, initialize_store_roots};
        use std::os::unix::fs::PermissionsExt as _;

        let args = [
            "verify",
            "--target",
            "android",
            "--format",
            "json",
            "--no-progress",
        ];
        let valid = r#"{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json","selector":{"kind":"test","framework":"junit","test_id":"signupIdentifierDefaultsToEmail","suite":null},"attempts":[{"number":1,"outcome":"passed","started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","message":null}],"counts":{"selected":1,"passed":1,"failed":0,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","attachments":[]}"#;
        let wrong_selector = valid.replace("signupIdentifierDefaultsToEmail", "differentCase");
        let replace = format!(
            "/bin/mv \"$5\" \"$5.original\" || exit 91\n/bin/cat > \"$5\" <<'OUTPUT'\n{valid}\nOUTPUT"
        );
        let wrong_selector = format!("/bin/cat > \"$5\" <<'OUTPUT'\n{wrong_selector}\nOUTPUT");
        let huge = format!(
            "/bin/dd if=/dev/null of=\"$5\" bs=1 count=0 seek={}",
            MAX_RESULT_BYTES + 1
        );
        let symlink = r#"/bin/mv "$5" "$5.original" || exit 91
/bin/ln -s "$PWD/../protected-result" "$5""#;
        let malformed = r#"printf '{' > "$5""#;
        for (case, command) in [
            ("replaced", replace.as_str()),
            ("symlink", symlink),
            ("oversized", huge.as_str()),
            ("selector", wrong_selector.as_str()),
            ("malformed", malformed),
        ] {
            let repository = crate::test_support::example_repository()?;
            let root = repository.path();
            let executable = root.join("apps/android/gradlew");
            fs::create_dir_all(executable.parent().ok_or("fixture runner parent")?)?;
            let sentinel = root.join("apps/protected-result");
            fs::write(&sentinel, b"retained evidence")?;
            let script =
                format!("#!/bin/sh\nset -e\n{command}\n/usr/bin/touch ../worker-finished\n");
            fs::write(&executable, &script)?;
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
            let host = fixture_host(
                root,
                "apps/android",
                "runner.android",
                "apps/android/gradlew",
                script.as_bytes(),
            )?;
            initialize_fixture_git(root)?;
            let approval = fixture_approval(args, root, &host)?;
            let ParseOutcome::Run(parsed) = parse(args)? else {
                return Err("unexpected help".into());
            };
            let error = execute_with_host(parsed, root, Some(&host), Some(&approval), None)
                .err()
                .ok_or("unsafe worker output accepted")?;
            let confinement = error.downcast_ref::<ConfinedReadError>();
            let normalized = error.downcast_ref::<TestResultReadError>();
            let result =
                root.join(".eqm/work/binding.android.auth_signup/identifier_behavior/result.json");
            match case {
                "replaced" => {
                    assert!(
                        matches!(confinement, Some(ConfinedReadError::Changed)),
                        "{error}"
                    );
                    assert_eq!(fs::read_to_string(result)?.trim_end(), valid);
                }
                "symlink" => {
                    assert!(
                        matches!(confinement, Some(ConfinedReadError::Symlink)),
                        "{error}"
                    );
                    assert!(fs::symlink_metadata(result)?.is_symlink());
                }
                "oversized" => {
                    assert!(
                        matches!(normalized, Some(TestResultReadError::TooLarge)),
                        "{error}"
                    );
                    assert!(!result.exists());
                }
                "selector" => {
                    assert!(
                        matches!(normalized, Some(TestResultReadError::SelectorMismatch)),
                        "{error}"
                    );
                    assert!(!result.exists());
                }
                _ => {
                    assert!(
                        matches!(normalized, Some(TestResultReadError::Protocol(_))),
                        "{error}"
                    );
                    assert!(!result.exists());
                }
            }
            assert!(root.join("apps/worker-finished").exists(), "{case}");
            assert!(
                root.join(".eqm/results").symlink_metadata().is_err(),
                "{case}"
            );
            assert_eq!(fs::read(&sentinel)?, b"retained evidence", "{case}");
            let repository_root = root.canonicalize()?;
            let store = initialize_store_roots(StoreLocation::Development {
                repository: &repository_root,
            })?;
            let mut index = StoreEvidenceIndex::open(&store)?;
            let plan = PlanId::new(format!(
                "local.{}",
                digest_id_segments(approval.plan_digest())
            ))?;
            let history = index.campaign_history(&plan)?;
            assert_eq!(history.len(), 1);
            let runs = history[0].runs();
            assert_eq!(runs.len(), 1);
            let detail = runs[0]
                .invocation()
                .ok_or("missing invocation detail on reopen")?;
            assert_eq!(detail.expected_cases, ["signupIdentifierDefaultsToEmail"]);
            assert_eq!(
                runs[0].state(),
                RunState::Terminal(eqm_application::AcquisitionOutcome::Failed)
            );
            assert_eq!(
                detail.terminal,
                Some(if case == "oversized" {
                    AcquisitionTerminal::OutputLimitExceeded
                } else {
                    AcquisitionTerminal::InvalidResult
                })
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preview_fingerprints_distinguish_large_binding_and_profile_revisions()
    -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let configuration = root.join("eqm.toml");
        let v1 = fs::read_to_string(&configuration)?
            .replace(
                "schemas/v2/manifest/workspace",
                "schemas/v1/manifest/workspace",
            )
            .replace(
                "\"eqm/contracts/**/*.toml\"",
                "\"eqm/contracts/auth.*.toml\", \"eqm/contracts/account.create.toml\"",
            );
        fs::write(configuration, v1)?;
        let executable = root.join("apps/android/gradlew");
        fs::create_dir_all(executable.parent().ok_or("fixture program parent")?)?;
        fs::write(&executable, b"#!/bin/sh\nexit 82\n")?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        let preview = |profile: &str| -> Result<AcquisitionPreviewDto, Box<dyn Error>> {
            let ParseOutcome::Run(parsed) = parse([
                "--profile",
                profile,
                "verify",
                "--dry-run",
                "--target",
                "android",
            ])?
            else {
                return Err("unexpected help".into());
            };
            let execution = execute(parsed, root)?;
            assert_eq!(execution.exit_code, 0);
            Ok(serde_json::from_value(
                execution.payload.json["result"]["plan"].clone(),
            )?)
        };
        let binding = root.join("eqm/bindings/android.auth_signup.toml");
        let original = fs::read_to_string(&binding)?;
        fs::write(
            &binding,
            original.replace("revision = 1", "revision = 9007199254740992"),
        )?;
        let first = preview("audience.default")?;
        fs::write(
            &binding,
            original.replace("revision = 1", "revision = 9007199254740993"),
        )?;
        let second = preview("audience.default")?;
        assert_eq!(first.workspace_digest, second.workspace_digest);
        assert_ne!(first.context_digest, second.context_digest);
        assert_ne!(first.plan_digest, second.plan_digest);
        fs::write(&binding, original)?;

        let profile = root.join("eqm/profiles/audience.default.toml");
        let original = fs::read_to_string(&profile)?;
        fs::write(
            profile,
            original.replace("revision = 1", "revision = 9007199254740992"),
        )?;
        fs::write(
            root.join("eqm/profiles/audience.next.toml"),
            original.replace("revision = 1", "revision = 9007199254740993"),
        )?;
        let first = preview("audience.default@9007199254740992")?;
        let second = preview("audience.default@9007199254740993")?;
        assert_eq!(first.workspace_digest, second.workspace_digest);
        assert_ne!(first.context_digest, second.context_digest);
        assert_ne!(first.plan_digest, second.plan_digest);
        Ok(())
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
            dispatch_acquisition(
                &first,
                &bindings,
                AcquisitionBackend::Local {
                    context: &context,
                    locked_program: None,
                },
            ),
            Err(eqm_application::acquisition::BackendExecutionError::Local(
                eqm_runner::LocalExecutionError::ProgramDigestMismatch
            ))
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

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn successful_workers_do_not_establish_complete_policy_conformance()
    -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        for (minimum, attempt, passed, skipped, outcome) in [
            (2, "passed", 1, 0, "passed"),
            (1, "skipped", 0, 1, "missing"),
        ] {
            let repository = crate::test_support::example_repository()?;
            let root = repository.path();
            let policy_path = root.join("eqm/policies/consumer.critical_flow.toml");
            let policy = fs::read_to_string(&policy_path)?
                .replace(
                    "minimum_trust = \"trusted_ci\"",
                    "minimum_trust = \"untrusted_local\"",
                )
                .replace("minimum_count = 1", &format!("minimum_count = {minimum}"));
            fs::write(policy_path, policy)?;
            let observed = "2026-08-07T12:00:00Z";
            let mut output = serde_json::json!({
                "schema": "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json",
                "selector": {"kind":"test", "framework":"junit", "test_id":"signupIdentifierDefaultsToEmail", "suite":null},
                "attempts": [{"number":1,"outcome":attempt,"started_at":observed,"finished_at":observed,"message":null}],
                "counts":{"selected":1,"passed":passed,"failed":0,"skipped":skipped,"filtered":0,"quarantined":0},
                "started_at":observed, "finished_at":observed, "attachments":[]
            });
            let script = b"#!/bin/sh\n/bin/cat fixture-result.json > \"$5\"\n";
            let program = "apps/android/gradlew";
            let fixture_output = root.join("apps/android/fixture-result.json");
            fs::create_dir_all(root.join("apps/android"))?;
            fs::write(root.join(program), script)?;
            fs::set_permissions(root.join(program), fs::Permissions::from_mode(0o700))?;
            initialize_fixture_git(root)?;
            let host = fixture_host(root, "apps/android", "runner.android", program, script)?;
            let args = [
                "verify",
                "--target",
                "android",
                "--format",
                "json",
                "--no-progress",
            ];
            let approval = fixture_approval(args, root, &host)?;
            let acquire = || -> Result<CommandExecution, Box<dyn Error>> {
                let ParseOutcome::Run(parsed) = parse(args)? else {
                    return Err("unexpected help".into());
                };
                execute_with_host(parsed, root, Some(&host), Some(&approval), None)
            };
            fs::write(&fixture_output, serde_json::to_vec(&output)?)?;
            let execution = acquire()?;
            let checked_report = VerifyExecutionReportV2Dto::from_json(&serde_json::to_vec(
                &execution.payload.json,
            )?)?;
            assert!(LegacyVerifyReport::from_json(&checked_report.to_json()?).is_err());
            let mut no_clock = execution.payload.json.clone();
            no_clock["context"]
                .as_object_mut()
                .ok_or("verification context")?
                .remove("evaluated_at");
            assert!(
                VerifyExecutionReportV2Dto::from_json(&serde_json::to_vec(&no_clock)?).is_err()
            );
            let result = &execution.payload.json["result"];
            assert_eq!(execution.exit_code, 1, "{result}");
            assert_eq!(result["acquisition"]["selected"], 1);
            assert_eq!(result["acquisition"]["published"], 1);
            assert_eq!(result["acquisition"]["outcomes"][outcome], 1);
            assert_eq!(result["conformance"]["status"], "nonconformant");
            assert_eq!(result["conformance"]["targets"]["android"], "nonconformant");
            assert_eq!(result["conformance"]["targets"]["ios"], "nonconformant");
            assert!(
                execution
                    .payload
                    .human
                    .contains("conformance nonconformant")
            );
            let digest = &result["evidence_results"][0];
            let ParseOutcome::Run(check) = parse([
                "check",
                "--target",
                "android",
                "--unit",
                "account.create.signup.identifier",
            ])?
            else {
                return Err("unexpected help".into());
            };
            let checked = super::super::check::execute(check, root)?;
            let findings = checked.payload.json["result"]["findings"]
                .as_array()
                .ok_or("check findings")?;
            assert!(
                findings.iter().any(|finding| {
                    finding["evidence"] == *digest && finding["status"] == "missing"
                }),
                "{}",
                checked.payload.json
            );

            if minimum == 2 {
                let original = checked_report
                    .result
                    .evidence_results
                    .first()
                    .ok_or("published digest")?;
                let hex = original.strip_prefix("sha256:").ok_or("digest domain")?;
                let published = root.join(".eqm/results").join(format!("{hex}.json"));
                let parked = root.join(".eqm/parked-fixture.json");
                fs::rename(&published, &parked)?;
                output["attempts"][0]["message"] = serde_json::json!("second result");
                fs::write(&fixture_output, serde_json::to_vec(&output)?)?;
                let unavailable = acquire()?;
                assert_eq!(unavailable.exit_code, 5);
                let recovered = VerifyExecutionReportV2Dto::from_json(&serde_json::to_vec(
                    &unavailable.payload.json,
                )?)?;
                assert_eq!(
                    recovered.result.conformance.status,
                    VerifyConformanceStatusDto::Unavailable
                );
                assert_eq!(recovered.result.acquisition.published.get(), 1);
                let new_digest = recovered
                    .result
                    .evidence_results
                    .first()
                    .ok_or("second digest")?;
                assert_ne!(new_digest, original);
                eqm_runner::validate_published_result(root, new_digest.parse()?)?;
                assert!(unavailable.payload.human.contains(new_digest));
                fs::rename(parked, published)?;
            }

            output["selector"]["test_id"] = serde_json::json!("different_test");
            fs::write(&fixture_output, serde_json::to_vec(&output)?)?;
            let count = fs::read_dir(root.join(".eqm/results"))?.count();
            let omitted = acquire()
                .err()
                .ok_or("different test received evidence credit")?;
            assert_eq!(
                omitted.downcast_ref::<TestResultReadError>(),
                Some(&TestResultReadError::SelectorMismatch)
            );
            assert_eq!(fs::read_dir(root.join(".eqm/results"))?.count(), count);
        }
        Ok(())
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[test]
    fn fake_runner_writes_one_valid_immutable_result() -> Result<(), Box<dyn Error>> {
        use eqm_application::storage::sqlite::{
            CampaignHistoryError, IndexRebuildError, IndexRebuildLimits, StoreEvidenceIndex,
        };
        use eqm_application::storage::{StoreLocation, initialize_store_roots};
        use std::num::NonZeroUsize;
        use std::os::unix::fs::PermissionsExt as _;

        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/android-ios");
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::copy(source.join("eqm.toml"), root.join("eqm.toml"))?;
        fs::copy(source.join("eqm.lock"), root.join("eqm.lock"))?;
        fs::copy(source.join(".gitignore"), root.join(".gitignore"))?;
        copy_tree(&source.join("eqm"), &root.join("eqm"))?;
        fs::create_dir_all(root.join("apps/android"))?;
        let script = root.join("apps/android/gradlew");
        fs::write(
            &script,
            r##"#!/bin/sh
if [ -f ../attempt-protected-write ]; then
    printf 'modified\n' > ../../protected.fixture || exit 1
fi
printf 'android\n' >> ../execution-order || exit 1
if [ -f ../inject-manifest-replacement ]; then
    /bin/cp ../changed-runner.toml ../../eqm/runners/runner.ios.toml || exit 1
    /usr/bin/touch ../first-edited-manifest || exit 1
fi
if [ -f ../inject-path-replacement ]; then
    /bin/mv ../ios ../unapproved || exit 1
    /bin/ln -s unapproved ../ios || exit 1
    /usr/bin/touch ../first-replaced || exit 1
fi
printf '%s' "$5" > ../observed-result-path || exit 1
/bin/cat > "$5" <<'JSON'
{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json","selector":{"kind":"test","framework":"junit","test_id":"signupIdentifierDefaultsToEmail","suite":null},"attempts":[{"number":1,"outcome":"passed","started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","message":null}],"counts":{"selected":1,"passed":1,"failed":0,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","attachments":[]}
JSON
"##,
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
        let second_script = root.join("apps/ios/bin/run-xctest");
        fs::create_dir_all(second_script.parent().ok_or("runner parent")?)?;
        let second_bytes = br##"#!/bin/sh
printf 'ios\n' >> ../execution-order || exit 1
/usr/bin/touch ../second-started || exit 1
if [ -f ../fail-second ]; then
    exit 19
fi
if [ -f ../hold-second ]; then
    exec /bin/sleep 12
fi
/bin/cat > "$6" <<'JSON'
{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json","selector":{"kind":"test","framework":"xctest","test_id":"testSignupIdentifierDefaultsToEmail","suite":null},"attempts":[{"number":1,"outcome":"passed","started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","message":null}],"counts":{"selected":1,"passed":1,"failed":0,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","attachments":[]}
JSON
"##;
        fs::write(&second_script, second_bytes)?;
        fs::set_permissions(&second_script, fs::Permissions::from_mode(0o700))?;
        initialize_fixture_git(root)?;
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
            &fs::read(&script)?,
        )?;
        host.trusted_path = Some("/bin:relative".into());
        let ParseOutcome::Run(untrusted) = parse(args)? else {
            return Err("unexpected help".into());
        };
        assert!(
            matches!(execute_with_host(untrusted, root, Some(&host), None, None), Err(error) if matches!(error.downcast_ref::<HostExecutionError>(), Some(HostExecutionError::EnvironmentDenied)))
        );
        assert!(!root.join(".eqm").exists());
        host.trusted_path = Some("/usr/bin:/bin".into());
        let ParseOutcome::Run(offline) = parse(args.into_iter().chain(["--offline"]))? else {
            return Err("unexpected help".into());
        };
        assert!(
            matches!(execute_with_host(offline, root, Some(&host), None, None), Err(error) if error.to_string().contains("network-enforced backend"))
        );
        assert!(!root.join(".eqm").exists());
        let approval = fixture_approval(args, root, &host)?;
        let mut isolated_host = host.clone();
        isolated_host.protection = eqm_application::host_execution::WorkerProtection::Isolated;
        let isolated_approval = fixture_approval(args, root, &isolated_host)?;
        let protected = root.join("protected.fixture");
        let trigger = root.join("apps/attempt-protected-write");
        fs::write(&protected, b"protected")?;
        fs::write(&trigger, [])?;
        let ParseOutcome::Run(isolated) = parse(args)? else {
            return Err("unexpected help".into());
        };
        let denied_isolation = execute_with_host(
            isolated,
            root,
            Some(&isolated_host),
            Some(&isolated_approval),
            None,
        )
        .err()
        .ok_or("unsupported isolated worker ran")?;
        assert_eq!(
            denied_isolation.downcast_ref::<HostExecutionError>(),
            Some(&HostExecutionError::IsolationUnavailable)
        );
        assert_eq!(fs::read(protected)?, b"protected");
        assert!(!root.join("apps/execution-order").exists());
        assert!(!root.join(".eqm").exists());
        fs::remove_file(trigger)?;
        let denied = |args: &[&str],
                      authority: &LocalHostPolicy,
                      grant: Option<&LocalPlanApproval>|
         -> Result<(), Box<dyn Error>> {
            let ParseOutcome::Run(request) = parse(args.iter().copied())? else {
                return Err("unexpected help".into());
            };
            let error = execute_with_host(request, root, Some(authority), grant, None)
                .err()
                .ok_or("unapproved invocation ran")?;
            assert_eq!(
                error.downcast_ref::<AcquisitionError>(),
                Some(&AcquisitionError::Unauthorized)
            );
            assert!(!root.join(".eqm").exists());
            assert!(!root.join("apps/observed-result-path").exists());
            Ok(())
        };
        denied(&args, &host, None)?;
        denied(&["verify", "--target", "android"], &host, Some(&approval))?;
        let mut different_host = host.clone();
        different_host.trusted_path = Some("/bin:/usr/bin".into());
        denied(&args, &different_host, Some(&approval))?;

        let manifest_path = root.join("eqm/runners/runner.android.toml");
        let manifest = fs::read_to_string(&manifest_path)?;
        fs::write(
            &manifest_path,
            manifest.replace("connectedCheck", "changedArgument"),
        )?;
        denied(&args, &host, Some(&approval))?;
        fs::write(&manifest_path, &manifest)?;
        let approved_program = fs::read(&script)?;
        fs::write(&script, b"#!/bin/sh\nexit 29\n")?;
        denied(&args, &host, Some(&approval))?;
        fs::write(&script, approved_program)?;

        let execution = execute_with_host(parsed, root, Some(&host), Some(&approval), None)?;
        assert_eq!(execution.exit_code, 7);
        let results = fs::read_dir(root.join(".eqm/results"))?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(results.len(), 1);
        let bytes = fs::read(results[0].path())?;
        let persisted = EvidenceResultDto::from_json(&bytes)?;
        let directory = root.join(".eqm/results");
        let imported = directory.join("imported-evidence.json");
        fs::write(&imported, &bytes)?;
        let publication_stage = tempfile::NamedTempFile::new_in(&directory)?;
        let ParseOutcome::Run(doctor) = parse(["doctor", "--format", "json", "--offline"])? else {
            return Err("unexpected help".into());
        };
        let doctor = super::super::doctor::execute(doctor, root)?;
        assert_eq!(doctor.exit_code, 0, "{}", doctor.payload.json);
        assert_eq!(doctor.payload.json["result"]["status"], "ok");
        assert_eq!(fs::read(results[0].path())?, bytes);
        assert_eq!(fs::read(&imported)?, bytes);
        assert_eq!(fs::metadata(publication_stage.path())?.len(), 0);
        drop(publication_stage);
        fs::remove_file(imported)?;
        let validator =
            crate::test_support::schema_validator(eqm_protocol::VERIFICATION_RESULT_SCHEMA_V2)?;
        assert!(
            validator.is_valid(&execution.payload.json),
            "{}",
            execution.payload.json
        );
        let mut failure_output = Vec::new();
        let mut failure_stderr = Vec::new();
        let mut reporter = crate::renderer::StderrReporter::new(&mut failure_stderr, true);
        let failed_sink = root.join("apps");
        let failed_sink = crate::renderer::prepare_explicit_output(&failed_sink)?;
        assert_eq!(
            crate::failure::finish_command(
                crate::cli::CommandName::Verify,
                crate::cli::OutputFormat::Json,
                CommandExecution {
                    payload: execution.payload.clone(),
                    exit_code: execution.exit_code
                },
                Some(&failed_sink),
                &mut failure_output,
                &mut reporter,
            ),
            6
        );
        let error = eqm_protocol::CommandFailureReportV2Dto::from_json(&failure_output)?;
        let validator =
            crate::test_support::schema_validator(eqm_protocol::COMMAND_FAILURE_SCHEMA_V2)?;
        assert!(validator.is_valid(&serde_json::from_slice(&failure_output)?));
        assert_eq!(
            error.error.code,
            eqm_protocol::CommandFailureCode::OutputFailed
        );
        assert_eq!(
            error.error.committed_evidence.as_slice(),
            std::slice::from_ref(&persisted.result_digest)
        );
        assert!(failure_stderr.is_empty());
        struct BrokenStdout;
        impl std::io::Write for BrokenStdout {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut failure_stderr = Vec::new();
        let mut reporter = crate::renderer::StderrReporter::new(&mut failure_stderr, true);
        assert_eq!(
            crate::failure::finish_command(
                crate::cli::CommandName::Verify,
                crate::cli::OutputFormat::Json,
                execution,
                None,
                &mut BrokenStdout,
                &mut reporter,
            ),
            6
        );
        let fallback = eqm_protocol::CommandFailureReportV2Dto::from_json(&failure_stderr)?;
        assert_eq!(
            fallback.error.committed_evidence,
            error.error.committed_evidence
        );
        assert_eq!(fs::read(results[0].path())?, bytes);
        assert_eq!(persisted.claimed_trust, "untrusted_local");
        assert_eq!(
            persisted.producer,
            "producer://local/eqm/v1-development-dirty"
        );
        let order = fs::read(root.join("apps/execution-order"))?;
        let ParseOutcome::Run(check) = parse([
            "check",
            "--unit",
            "account.create.signup.identifier",
            "--target",
            "android",
            "--format",
            "json",
            "--no-progress",
        ])?
        else {
            return Err("check fixture request".into());
        };
        let checked = super::super::check::execute(check, root)?;
        assert!(
            checked.payload.json["result"]["findings"]
                .as_array()
                .ok_or("check findings")?
                .iter()
                .any(|finding| finding["evidence"] == persisted.result_digest
                    && finding["status"] == "failed")
        );
        assert!(
            checked.payload.json["diagnostics"]
                .as_array()
                .ok_or("check diagnostics")?
                .iter()
                .any(|diagnostic| diagnostic["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("Insufficient")))
        );
        assert_eq!(fs::read(root.join("apps/execution-order"))?, order);
        let budget = NonZeroUsize::new(4096).ok_or("fixture recovery budget")?;
        let recovery_limits = IndexRebuildLimits {
            rows: budget,
            manifest_bytes: budget,
            original_bytes: budget,
            directory_entries: budget,
        };
        let source_repository = root.canonicalize()?;
        let source_store = initialize_store_roots(StoreLocation::Development {
            repository: &source_repository,
        })?;
        let mut source_index = StoreEvidenceIndex::open(&source_store)?;
        let recovery = source_index.capture_rebuild_manifest(recovery_limits)?;
        let restored = tempfile::tempdir()?;
        let restored_repository = restored.path().canonicalize()?;
        let restored_store = initialize_store_roots(StoreLocation::Development {
            repository: &restored_repository,
        })?;
        let mut restored_index = StoreEvidenceIndex::open(&restored_store)?;
        assert!(matches!(
            restored_index.rebuild_from_manifest(recovery.bytes(), recovery.digest(), recovery_limits),
            Err(IndexRebuildError::AcquisitionResult { digest, .. }) if digest.to_string() == persisted.result_digest
        ));
        let restored_results = restored_repository.join(".eqm/results");
        fs::create_dir(&restored_results)?;
        let restored_result = restored_results.join(results[0].file_name());
        fs::write(&restored_result, b"corrupt result")?;
        assert!(matches!(
            restored_index.rebuild_from_manifest(
                recovery.bytes(),
                recovery.digest(),
                recovery_limits
            ),
            Err(IndexRebuildError::AcquisitionResult { .. })
        ));
        fs::write(&restored_result, &bytes)?;
        restored_index.rebuild_from_manifest(
            recovery.bytes(),
            recovery.digest(),
            recovery_limits,
        )?;
        let first_plan = PlanId::new(format!(
            "local.{}",
            digest_id_segments(approval.plan_digest())
        ))?;
        assert_eq!(
            restored_index.campaign_history(&first_plan)?,
            source_index.campaign_history(&first_plan)?
        );
        drop(source_index);
        let approved_output = root
            .canonicalize()?
            .join(".eqm/work/binding.android.auth_signup/identifier_behavior/result.json");
        assert_eq!(
            fs::read_to_string(root.join("apps/observed-result-path"))?,
            approved_output.to_str().ok_or("fixture output path")?
        );
        assert!(!approved_output.exists());

        let second = fixture_host(
            root,
            "apps/ios",
            "runner.ios",
            "apps/ios/bin/run-xctest",
            second_bytes,
        )?;
        host.targets.extend(second.targets);
        host.runners.extend(second.runners);
        let batch_args = [
            "verify",
            "--unit",
            "account.create.signup.identifier",
            "--format",
            "json",
            "--no-progress",
        ];
        let run_batch = |host: &LocalHostPolicy| -> Result<_, Box<dyn Error>> {
            let batch_approval = fixture_approval(batch_args, root, host)?;
            let ParseOutcome::Run(batch) = parse(batch_args)? else {
                return Err("unexpected help".into());
            };
            execute_with_host(batch, root, Some(host), Some(&batch_approval), None)
        };
        let launch_order = root.join("apps/execution-order");
        fs::remove_file(&launch_order)?;
        let mut stale_host = host.clone();
        let ios = stale_host
            .runners
            .get_mut(&eqm_domain::RunnerId::new("runner.ios")?)
            .ok_or("iOS authority")?;
        let program = ios
            .repository_programs
            .get_mut(&eqm_domain::RepoPath::new("apps/ios/bin/run-xctest")?)
            .ok_or("iOS executable")?;
        *program = Sha256Digest::hash_content(b"stale iOS executable");
        let error = run_batch(&stale_host)
            .err()
            .ok_or("later digest mismatch accepted")?;
        assert_eq!(
            error.downcast_ref::<AcquisitionError>(),
            Some(&AcquisitionError::Unauthorized)
        );
        assert!(!launch_order.exists());

        let ios_manifest = root.join("eqm/runners/runner.ios.toml");
        let original_runner = fs::read_to_string(&ios_manifest)?;
        fs::write(
            root.join("apps/changed-runner.toml"),
            original_runner.replace("Signup", "Altered"),
        )?;
        let manifest_switch = root.join("apps/inject-manifest-replacement");
        fs::write(&manifest_switch, [])?;
        let error = run_batch(&host)
            .err()
            .ok_or("later manifest substitution accepted")?;
        assert_eq!(
            error.downcast_ref::<AcquisitionError>().or_else(|| {
                error
                    .source()
                    .and_then(|cause| cause.downcast_ref::<AcquisitionError>())
            }),
            Some(&AcquisitionError::Unauthorized)
        );
        assert!(root.join("apps/first-edited-manifest").exists());
        assert!(!root.join("apps/second-started").exists());
        assert_eq!(fs::read_to_string(&launch_order)?, "android\n");
        fs::remove_file(manifest_switch)?;
        fs::write(ios_manifest, original_runner)?;

        let ios_binding = root.join("eqm/bindings/ios.auth_signup.toml");
        let original_binding = fs::read_to_string(&ios_binding)?;
        fs::write(
            &ios_binding,
            original_binding.replace("binding.ios.auth_signup", "binding.android.auth_signup.ios"),
        )?;
        fs::remove_file(&launch_order)?;
        let ordered = run_batch(&host)?;
        assert_eq!(ordered.exit_code, 7);
        assert_eq!(fs::read_to_string(&launch_order)?, "ios\nandroid\n");
        fs::write(ios_binding, original_binding)?;
        fs::remove_file(root.join("apps/second-started"))?;

        fs::remove_dir_all(root.join(".eqm/results"))?;
        fs::remove_file(&launch_order)?;
        let batch_approval = fixture_approval(batch_args, root, &host)?;
        let run_cancellable_batch = |token: &CancellationToken| -> Result<_, Box<dyn Error>> {
            let ParseOutcome::Run(batch) = parse(batch_args)? else {
                return Err("unexpected help".into());
            };
            execute_authorized(batch, root, Some(&host), Some(&batch_approval), None, token)
        };
        let already_cancelled = CancellationToken::default();
        already_cancelled.cancel();
        let cancelled = run_cancellable_batch(&already_cancelled)?;
        assert_eq!(
            cancelled.exit_code,
            super::super::ACQUISITION_CANCELLED_EXIT
        );
        assert!(!launch_order.exists() && !root.join(".eqm/results").exists());

        let hold = root.join("apps/hold-second");
        fs::write(&hold, [])?;
        let cancellation = CancellationToken::default();
        let stop = cancellation.clone();
        let second_started = root.join("apps/second-started");
        let signal = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                if second_started.exists() {
                    stop.cancel();
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            stop.cancel();
            false
        });
        let execution = run_cancellable_batch(&cancellation);
        assert!(signal.join().map_err(|_| "cancellation fixture panicked")?);
        let execution = execution?;
        assert_eq!(
            execution.exit_code,
            super::super::ACQUISITION_CANCELLED_EXIT
        );
        let cancelled_report =
            VerifyExecutionReportV2Dto::from_json(&serde_json::to_vec(&execution.payload.json)?)?;
        assert!(LegacyVerifyReport::from_json(&cancelled_report.to_json()?).is_err());
        let mut null_clock = execution.payload.json.clone();
        null_clock["context"]["evaluated_at"] = serde_json::Value::Null;
        assert!(VerifyExecutionReportV2Dto::from_json(&serde_json::to_vec(&null_clock)?).is_err());
        let mut claimed_target = execution.payload.json.clone();
        claimed_target["result"]["conformance"]["targets"]["android"] =
            serde_json::json!("conformant");
        assert!(
            VerifyExecutionReportV2Dto::from_json(&serde_json::to_vec(&claimed_target)?).is_err()
        );
        assert_eq!(fs::read_to_string(&launch_order)?, "android\nios\n");
        let results = fs::read_dir(root.join(".eqm/results"))?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(results.len(), 1);
        let committed = EvidenceResultDto::from_json(&fs::read(results[0].path())?)?;
        assert_eq!(
            execution.payload.json["result"]["evidence_results"],
            serde_json::json!([committed.result_digest])
        );
        assert_eq!(committed.target, "android");
        assert!(execution.payload.human.contains("cancelled"));
        assert!(execution.payload.human.contains(&committed.result_digest));
        let result_digest = committed.result_digest.parse()?;
        let repository = root.canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development {
            repository: &repository,
        })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        let plan = PlanId::new(format!(
            "local.{}",
            digest_id_segments(batch_approval.plan_digest())
        ))?;
        let history = index.campaign_history(&plan)?;
        assert!(history.iter().any(|campaign| {
            let terminals = campaign
                .runs()
                .iter()
                .filter_map(|run| run.invocation()?.terminal);
            terminals
                .clone()
                .any(|terminal| terminal == AcquisitionTerminal::Published(result_digest))
                && terminals
                    .clone()
                    .any(|terminal| terminal == AcquisitionTerminal::Cancelled)
        }));
        index.check_acquisition_result(result_digest)?;
        let parked_result = root.join(".eqm/parked-result.json");
        fs::rename(results[0].path(), &parked_result)?;
        assert!(matches!(
            index.check_acquisition_result(result_digest),
            Err(CampaignHistoryError::ResultUnavailable(_))
        ));
        assert_eq!(index.campaign_history(&plan)?, history);
        fs::rename(parked_result, results[0].path())?;
        drop(index);
        assert_eq!(
            execution.payload.json["result"]["acquisition"],
            serde_json::json!({"selected": 2, "published": 1, "cancelled": true, "outcomes": {"passed": 1}})
        );
        assert_eq!(
            execution.payload.json["result"]["conformance"]["status"],
            "not_evaluated"
        );
        fs::remove_file(hold)?;
        fs::remove_file(root.join("apps/second-started"))?;
        let fail_second = root.join("apps/fail-second");
        fs::write(&fail_second, [])?;
        let partial = run_batch(&host)
            .err()
            .ok_or("second worker failure was lost")?;
        let failure =
            crate::failure::execution_failure(crate::cli::CommandName::Verify, partial.as_ref());
        assert_eq!(
            failure.error.code,
            eqm_protocol::CommandFailureCode::AcquisitionFailed
        );
        assert_eq!(failure.error.committed_evidence.len(), 1);
        let digest = failure
            .error
            .committed_evidence
            .first()
            .ok_or("missing committed result")?;
        eqm_runner::validate_published_result(root, digest.parse()?)?;
        fs::remove_file(fail_second)?;
        fs::remove_file(root.join("apps/second-started"))?;
        let ParseOutcome::Run(batch) = parse(batch_args)? else {
            return Err("unexpected help".into());
        };
        let mut encoded_receipts = None;
        let failed_report = execute_authorized_with_report(
            batch,
            root,
            Some(&host),
            Some(&batch_approval),
            None,
            &CancellationToken::default(),
            |report, _| {
                encoded_receipts = Some(report.result.evidence_results.clone());
                Err(eqm_protocol::BoundedJsonError::LimitExceeded.into())
            },
        )
        .err()
        .ok_or("forced report encoding succeeded")?;
        let failure = crate::failure::execution_failure(
            crate::cli::CommandName::Verify,
            failed_report.as_ref(),
        );
        assert_eq!(
            failure.error.code,
            eqm_protocol::CommandFailureCode::ResourceLimit
        );
        assert_eq!(
            failure.error.committed_evidence,
            encoded_receipts.ok_or("fixture did not reach report encoding")?
        );
        assert_eq!(failure.error.committed_evidence.len(), 2);
        for digest in failure.error.committed_evidence.iter() {
            eqm_runner::validate_published_result(root, digest.parse()?)?;
        }
        fs::remove_file(root.join("apps/second-started"))?;
        let cancelled_stage = root.join(".eqm/work/binding.ios.auth_signup");
        assert!(
            !cancelled_stage
                .join("identifier_behavior/result.json")
                .exists()
        );
        fs::remove_dir_all(cancelled_stage)?;

        fs::write(root.join("apps/inject-path-replacement"), [])?;
        let error = run_batch(&host).err().ok_or("stale target accepted")?;
        assert!(
            matches!(
                error.downcast_ref::<HostExecutionError>().or_else(|| {
                    error
                        .source()
                        .and_then(|cause| cause.downcast_ref::<HostExecutionError>())
                }),
                Some(HostExecutionError::PathDenied)
            ),
            "{error}"
        );
        assert!(root.join("apps/first-replaced").is_file());
        assert!(!root.join("apps/second-started").exists());
        assert!(!approved_output.exists());
        assert!(!root.join(".eqm/work/binding.ios.auth_signup").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn opted_in_native_tests_share_only_compatible_disjoint_work() -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/android-ios");
        let mut unbatched = None;
        for (opt_in, approved_boundary, overlapping, edits_source, expected_starts) in [
            (false, true, false, false, 3),
            (true, false, false, false, 3),
            (true, true, false, false, 2),
            (true, true, true, false, 3),
            (true, true, false, true, 3),
        ] {
            let directory = tempfile::tempdir()?;
            let root = directory.path();
            for name in ["eqm.toml", "eqm.lock", ".gitignore"] {
                fs::copy(source.join(name), root.join(name))?;
            }
            copy_tree(&source.join("eqm"), &root.join("eqm"))?;
            for target in ["apps/android", "apps/ios"] {
                fs::create_dir_all(root.join(target))?;
            }

            let surface = root.join("eqm/contracts/auth.signup.identifier.toml");
            let authored = fs::read_to_string(&surface)?;
            fs::write(
                &surface,
                format!(
                    "{authored}\n[[requirements]]\nid = \"confirmation_visible\"\nlevel = \"required\"\nscope = \"each_target\"\nstatement = \"Confirmation is shown.\"\nfacets = [\"behavior\"]\n"
                ),
            )?;
            let participation = fs::read_to_string(
                root.join("eqm/contracts/participation.signup.identifier.toml"),
            )?;
            fs::write(
                root.join("eqm/contracts/participation.signup.confirmation.toml"),
                participation
                    .replace(
                        "participation.signup.identifier",
                        "participation.signup.confirmation",
                    )
                    .replace("#email_default", "#confirmation_visible"),
            )?;
            let android = root.join("eqm/bindings/android.auth_signup.toml");
            let original = fs::read_to_string(&android)?;
            let (_, evidence) = original
                .split_once("[[evidence]]")
                .ok_or("fixture evidence")?;
            let additional = evidence
                .replace("identifier_behavior", "other_behavior")
                .replace("#email_default", "#confirmation_visible");
            let duplicate =
                overlapping.then(|| evidence.replace("identifier_behavior", "repeat_behavior"));
            let mut authored = format!("{original}\n[[evidence]]{additional}");
            if let Some(duplicate) = duplicate {
                authored.push_str(&format!("\n[[evidence]]{duplicate}"));
            }
            fs::write(&android, authored)?;
            let ios = root.join("eqm/bindings/ios.auth_signup.toml");
            fs::write(
                ios,
                original
                    .replace("binding.android.", "binding.ios.")
                    .replace("target = \"android\"", "target = \"ios\"")
                    .replace("apps/android/", "apps/ios/"),
            )?;
            if opt_in {
                let runner = root.join("eqm/runners/runner.android.toml");
                let definition = fs::read_to_string(&runner)?;
                fs::write(
                    runner,
                    format!(
                        "{definition}\n[extensions]\n\"dev.equivalencematrix.shared_native_test\" = true\n"
                    ),
                )?;
            }

            let script = root.join("apps/android/gradlew");
            let program = b"#!/bin/sh\nprintf '%s\\n' \"$PWD\" >> ../../.eqm/shared-fixture-starts || exit 1\n/bin/cat ../../fixture-result.json > \"$5\" || exit 1\nif [ -f ../../fixture-next-result.json ]; then\n  /bin/cp ../../fixture-next-result.json ../../fixture-result.json || exit 1\nfi\n";
            fs::write(&script, program)?;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
            let result = r#"{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/test-result.schema.json","selector":{"kind":"test","framework":"junit","test_id":"signupIdentifierDefaultsToEmail","suite":null},"attempts":[{"number":1,"outcome":"passed","started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","message":null}],"counts":{"selected":1,"passed":1,"failed":0,"skipped":0,"filtered":0,"quarantined":0},"started_at":"2026-08-07T12:00:00Z","finished_at":"2026-08-07T12:00:01Z","attachments":[]}"#;
            fs::write(root.join("fixture-result.json"), result)?;
            if edits_source {
                fs::write(
                    root.join("fixture-next-result.json"),
                    result.replace("\"message\":null", "\"message\":\"updated tracked input\""),
                )?;
            }
            initialize_fixture_git(root)?;
            let head = fixture_git_head(root)?;
            let mut host = fixture_host(
                root,
                "apps/android",
                "runner.android",
                "apps/android/gradlew",
                program,
            )?;
            host.targets.insert(eqm_domain::RepoPath::new("apps/ios")?);
            let args = ["verify", "--format", "json", "--no-progress"];
            let mut approval = fixture_approval(args, root, &host)?;
            if approved_boundary {
                let worker = Sha256Digest::hash_content(program);
                for selection in [
                    "binding.android.auth_signup:identifier_behavior",
                    "binding.android.auth_signup:other_behavior",
                    "binding.ios.auth_signup:identifier_behavior",
                ] {
                    approval = approval.with_reviewed_repository_inputs(selection, worker);
                }
                if overlapping {
                    approval = approval.with_reviewed_repository_inputs(
                        "binding.android.auth_signup:repeat_behavior",
                        worker,
                    );
                }
            }
            let ParseOutcome::Run(parsed) = parse(args)? else {
                return Err("unexpected help".into());
            };
            let execution = execute_with_host(parsed, root, Some(&host), Some(&approval), None)?;
            let report = &execution.payload.json["result"];
            let starts = fs::read_to_string(root.join(".eqm/shared-fixture-starts"))?;
            assert_eq!(starts.lines().count(), expected_starts);
            assert_eq!(fixture_git_head(root)?, head);
            assert_eq!(
                starts
                    .lines()
                    .filter(|line| line.ends_with("apps/ios"))
                    .count(),
                1
            );
            let mut evidence_count = 0;
            let mut after_edit = 0;
            let mut observations = BTreeSet::new();
            for result in fs::read_dir(root.join(".eqm/results"))? {
                let evidence: serde_json::Value =
                    serde_json::from_slice(&fs::read(result?.path())?)?;
                assert_eq!(evidence["payload"]["execution"]["counts"]["selected"], 1);
                assert_eq!(evidence["payload"]["execution"]["attempts"][0]["number"], 1);
                if evidence["payload"]["execution"]["attempts"][0]["message"]
                    == "updated tracked input"
                {
                    after_edit += 1;
                }
                observations.insert(eqm_protocol::canonical_member_bytes(&serde_json::json!([
                    evidence["target"],
                    evidence["unit"],
                    evidence["requirements"],
                    evidence["facets"],
                    evidence["kind"],
                    evidence["payload"],
                    evidence["attachments"],
                ]))?);
                evidence_count += 1;
            }
            assert_eq!(evidence_count, if overlapping { 4 } else { 3 });
            assert_eq!(after_edit, if edits_source { 2 } else { 0 });
            if !opt_in {
                unbatched = Some((
                    report["acquisition"].clone(),
                    report["conformance"].clone(),
                    observations,
                ));
            } else if !overlapping {
                let (acquisition, conformance, reference) =
                    unbatched.as_ref().ok_or("unbatched evidence")?;
                assert_eq!(&report["acquisition"], acquisition);
                assert_eq!(&report["conformance"], conformance);
                if edits_source {
                    assert_ne!(&observations, reference);
                } else {
                    assert_eq!(&observations, reference);
                }
            }
        }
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
    fn initialize_fixture_git(root: &Path) -> Result<(), Box<dyn Error>> {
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
        )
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
