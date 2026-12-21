//! Non-executing structural, policy, and obligation checks.

use super::CommandExecution;
use super::evaluation;
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{SessionRequest, prepare};
use eqm_application::evaluation::evaluate_stored_development;
use eqm_application::{
    StructuralRoleObserver, prepare_development_scope, prepare_structural_observations,
};
use eqm_domain::{Diagnostic, DiagnosticCode, Severity, UtcInstant};
use eqm_engine::{ScopeSubject, diagnostic_registry};
use eqm_protocol::{
    CheckResultDto, CommandIdentity, DiagnosticDto, EvaluationModeDto, FacetStatusDto, FindingDto,
    InvocationContextDto, ReportEnvelope, ResultStatusDto, SarifLogDto,
};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::Path;

/// Runs `check` without invoking any runner or adapter.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    execute_at(parsed, start, None, None)
}

pub(super) fn execute_at(
    parsed: ParsedCli,
    start: &Path,
    instant: Option<UtcInstant>,
    observer: Option<&dyn StructuralRoleObserver>,
) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let legacy_mcp_report = parsed.global.legacy_mcp_report;
    let profiles = parsed.global.profiles.clone();
    let scenarios = parsed.global.scenarios.clone();
    let policy = parsed.global.policy.clone();
    let units = option_values(&parsed, "--unit");
    let targets = option_values(&parsed, "--target");
    let request =
        SessionRequest::new(parsed.global, parsed.command.name).with_evaluation_time(instant);
    let session = prepare(&request, start)?;
    let graph = session.finalized().graph();
    evaluation::validate_scope_filters(
        graph,
        units.iter().map(String::as_str),
        targets.iter().map(String::as_str),
    )?;
    let selection =
        evaluation::selection_request_with_scopes(policy.as_deref(), &profiles, &scenarios)?;
    let (prepared, identities) = prepare_development_scope(session.finalized(), &selection)?;
    let scope = prepared.derivation();
    let visible = |unit: &str, subject: Option<&ScopeSubject>| {
        (units.is_empty() || units.contains(unit))
            && (targets.is_empty()
                || subject.is_none_or(|subject| subject_matches(subject, &targets)))
    };
    if !scope
        .obligations
        .keys()
        .any(|key| visible(key.unit.as_str(), Some(&key.subject)))
        && !scope
            .unresolved
            .iter()
            .any(|key| visible(key.unit.as_str(), key.subject.as_ref()))
    {
        return Err("check selected no policy coordinates".into());
    }
    let mut findings = BTreeSet::new();
    let mut diagnostics = Vec::new();
    let mut counts = BTreeMap::new();

    let structure = prepare_structural_observations(&session, observer)?;
    for binding in graph.bindings().values() {
        let report = structure
            .reports()
            .get(binding.id())
            .ok_or("binding structure")?;
        let visible = (units.is_empty() || units.contains(binding.unit().as_str()))
            && (targets.is_empty() || targets.contains(binding.target().as_str()));
        for finding in &report.findings {
            let projected = evaluation::structural_finding(binding, finding);
            let structural_status = projected.status;
            *counts.entry(structural_status).or_insert(0) += 1;
            if !visible {
                continue;
            }
            let coordinate = projected
                .obligation
                .as_deref()
                .ok_or("structural finding coordinate")?;
            diagnostics.push(Diagnostic::new(
                DiagnosticCode::from_number(200).ok_or("diagnostic code")?,
                Severity::Error,
                format!("{coordinate} is {structural_status:?}: {:?}", finding.kind),
                None,
                Vec::new(),
                Some(
                    "Correct artifact structure and provide independent role observations.".into(),
                ),
            )?);
            findings.insert(projected);
        }
    }

    let evaluation = evaluate_stored_development(&session, &prepared)?;
    for (coordinate, decision) in evaluation.conformance().resolution().decisions() {
        let status = evaluation::facet_status(decision.status());
        *counts.entry(status).or_insert(0) += 1;
        if !evaluation::is_blocking_facet_status(status) {
            continue;
        }
        if !visible(coordinate.unit.as_str(), Some(&coordinate.subject)) {
            continue;
        }
        let id = identities
            .identities()
            .get(coordinate)
            .ok_or("prepared obligation identity")?
            .reference();
        let evidence = evaluation
            .evidence(coordinate)
            .and_then(|references| references.first())
            .map(ToString::to_string);
        diagnostics.push(evaluation::evidence_diagnostic(
            &id,
            decision,
            evidence.is_some(),
        )?);
        findings.insert(FindingDto {
            diagnostic_code: "EQM-E0500".to_owned(),
            obligation: Some(id),
            status,
            evidence,
            waiver: None,
        });
    }
    for coordinate in &prepared.derivation().unresolved {
        if coordinate.reason == eqm_engine::UnresolvedReason::NotApplicable {
            *counts.entry(FacetStatusDto::NotApplicable).or_insert(0) += 1;
            continue;
        }
        if coordinate.reason == eqm_engine::UnresolvedReason::UnmatchedPolicy {
            continue;
        }
        *counts.entry(FacetStatusDto::Unknown).or_insert(0) += 1;
        if (units.is_empty() || units.contains(coordinate.unit.as_str()))
            && (targets.is_empty()
                || coordinate.subject.as_ref().is_none_or(|subject| {
                    subject_matches(subject, &targets)
                        || coordinate.reason == eqm_engine::UnresolvedReason::UnknownParticipation
                }))
        {
            findings.insert(FindingDto {
                diagnostic_code: "EQM-E0501".to_owned(),
                obligation: Some(evaluation::unresolved_label(coordinate)),
                status: FacetStatusDto::Unknown,
                evidence: None,
                waiver: None,
            });
        }
    }
    diagnostics.extend(evaluation::scope_diagnostics(prepared.derivation())?);
    let blocking: u64 = counts
        .iter()
        .filter_map(|(&status, &count)| {
            evaluation::is_blocking_facet_status(status).then_some(count)
        })
        .sum();
    let status = if blocking > 0 {
        ResultStatusDto::Error
    } else {
        ResultStatusDto::Ok
    };
    let result = CheckResultDto {
        kind: CommandIdentity::Check,
        status,
        obligation_counts: counts,
        findings,
    };
    let domain_diagnostics = diagnostics.clone();
    let envelope = ReportEnvelope::new(
        CommandIdentity::Check,
        Some(session.workspace_digest()),
        context(offline, session.evaluation_time())?,
        Some(result),
        diagnostics.iter().map(DiagnosticDto::from_domain).collect(),
    )?;
    let json = serde_json::from_slice(&crate::renderer::result_bytes(
        &envelope,
        legacy_mcp_report,
        eqm_protocol::MAX_REPORT_JSON_BYTES,
    )?)?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human: if blocking == 0 {
                "check passed".to_owned()
            } else {
                format!("check found {blocking} blocking findings")
            },
            json,
            sarif: Some(serde_json::to_value(SarifLogDto::from_diagnostics(
                &domain_diagnostics,
                &diagnostic_registry()?,
            ))?),
            markdown: None,
        },
        exit_code: if blocking == 0 { 0 } else { 1 },
    })
}

fn option_values(parsed: &ParsedCli, name: &str) -> BTreeSet<String> {
    parsed
        .command
        .options
        .get(name)
        .into_iter()
        .flatten()
        .filter_map(Clone::clone)
        .collect()
}

fn subject_matches(subject: &ScopeSubject, targets: &BTreeSet<String>) -> bool {
    subject
        .targets()
        .iter()
        .any(|target| targets.contains(target.as_str()))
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
    use std::fs;

    #[test]
    fn check_is_nonexecuting_and_reports_stable_missing_obligations() -> Result<(), Box<dyn Error>>
    {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let before = fs::read_dir(root.join(".eqm"))
            .ok()
            .map(|entries| entries.count());
        let ParseOutcome::Run(parsed) = parse(["check", "--format", "json", "--no-progress"])?
        else {
            return Err("unexpected help".into());
        };
        let first = execute(parsed.clone(), root)?;
        let second = execute(parsed, root)?;
        assert_eq!(first.exit_code, 1);
        assert_eq!(first.payload.json["result"], second.payload.json["result"]);
        assert!(
            first.payload.json["result"]["obligation_counts"]["missing"]
                .as_u64()
                .is_some_and(|value| value > 0)
        );
        assert_eq!(
            before,
            fs::read_dir(root.join(".eqm"))
                .ok()
                .map(|entries| entries.count())
        );
        Ok(())
    }

    #[test]
    fn check_rejects_unknown_scope_before_evidence_access() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        for (option, value, expected) in [
            ("--target", "andriod", "unknown target"),
            ("--unit", "account.create.missing", "unknown unit"),
            ("--unit", "auth.otp_entry", "no policy coordinates"),
        ] {
            let ParseOutcome::Run(parsed) = parse(["check", option, value])? else {
                return Err("unexpected help".into());
            };
            let error = execute(parsed, repository.path())
                .err()
                .ok_or("foreign scope accepted")?;
            assert!(error.to_string().contains(expected), "{error}");
            assert!(!repository.path().join(".eqm").exists());
        }
        Ok(())
    }

    #[cfg(unix)]
    fn prepare_local_check(root: &Path, minimum_trust: &str) -> Result<(), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt;

        let policy = root.join("eqm/policies/consumer.critical_flow.toml");
        fs::write(
            &policy,
            fs::read_to_string(&policy)?.replace(
                "minimum_trust = \"trusted_ci\"",
                &format!("minimum_trust = \"{minimum_trust}\""),
            ),
        )?;
        let script = b"#!/bin/sh\nprintf invoked > runner-invoked\nexit 97\n";
        let executable = root.join("apps/android/gradlew");
        fs::create_dir_all(executable.parent().ok_or("fixture runner directory")?)?;
        fs::write(&executable, script)?;
        fs::set_permissions(executable, fs::Permissions::from_mode(0o755))?;
        for arguments in [
            &["init", "-q"][..],
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/eqm-fixture",
            ],
            &["add", "."],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        ] {
            fixture_git(root, arguments)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn fixture_git(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
        let output = std::process::Command::new("/usr/bin/git")
            .args(arguments)
            .current_dir(root)
            .output()?;
        assert!(
            output.status.success(),
            "fixture Git: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[cfg(unix)]
    fn seed_local_check(
        root: &Path,
        outcome: &str,
        observed: UtcInstant,
        expected_case: &str,
        campaign: &str,
        selected_count: u64,
    ) -> Result<eqm_domain::Sha256Digest, Box<dyn Error>> {
        use eqm_application::acquisition::{
            AcquisitionEvent, AcquisitionRunKey, AcquisitionTerminal, record_acquisition_event,
        };
        use eqm_domain::Sha256Digest;
        let session =
            eqm_application::prepare(&eqm_application::SessionRequest::new(None, observed), root)?;
        let runner = session
            .finalized()
            .graph()
            .runners()
            .values()
            .find(|runner| runner.id().as_str() == "runner.android")
            .ok_or("fixture runner")?;
        let program = Sha256Digest::hash_content(&fs::read(root.join("apps/android/gradlew"))?);
        let runner_digest = eqm_runner::observed_local_runner_identity(runner, program)
            .ok_or("fixture runner identity")?;
        let git = Path::new("/usr/bin/git").canonicalize()?;
        let (repository, source) =
            eqm_application::source::inspect_development_identity(root, &git)?;
        let request = evaluation::selection_request(None, &[])?;
        let (prepared, _) =
            eqm_application::prepare_development_scope(session.finalized(), &request)?;
        let profiles =
            eqm_application::evaluation::local_acquisition_profiles(prepared.selection())?;
        let selection = "binding.android.auth_signup:identifier_behavior";
        let selection_digest = Sha256Digest::hash_content(selection.as_bytes());
        let workspace = session.workspace_digest();
        let mut bytes = serde_json::json!({
            "schema": eqm_protocol::EVIDENCE_RESULT_SCHEMA.to_string(),
            "subject": {
                "repository": repository.as_str(),
                "repository_id_digest": Sha256Digest::hash_content(repository.as_str().as_bytes()).to_string(),
                "scope": {"kind": "target", "target": "android"},
                "source_commit": source.as_str(), "build_id": null, "artifact_digest": null,
                "target_configuration_digest": workspace.to_string(),
            },
            "target": "android", "unit": "account.create.signup.identifier",
            "requirements": ["account.create.signup.identifier#email_default"], "facets": ["behavior"],
            "kind": "test", "evidence_spec_digest": selection_digest.to_string(),
            "binding_digest": selection_digest.to_string(), "contract_digest": workspace.to_string(),
            "policy_digest": workspace.to_string(), "runner_digest": runner_digest.to_string(),
            "adapter_digest": null, "runtime_facts_digest": null, "release_record_digest": null,
            "profile_values": profiles, "producer": "producer://local/eqm/v1-development-unverified",
            "claimed_trust": "untrusted_local", "observed_at": observed.to_string(), "attachments": [],
            "payload": {
                "kind": "test",
                "execution": {
                    "attempts": [{"number": 1, "outcome": outcome, "started_at": observed.to_string(), "finished_at": observed.to_string(), "message": null}],
                    "counts": {"selected": selected_count, "passed": selected_count * u64::from(outcome == "passed"), "failed": selected_count * u64::from(outcome == "failed"), "skipped": 0, "filtered": 0, "quarantined": 0},
                    "started_at": observed.to_string(), "finished_at": observed.to_string(),
                },
            },
        });
        let digest = Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(&bytes)?);
        bytes["id"] = serde_json::Value::String(digest.to_string());
        bytes["result_digest"] = serde_json::Value::String(digest.to_string());
        let plan_digest = Sha256Digest::hash_content(b"reviewed synthetic check plan");
        let plan = "local.fixture".parse()?;
        let campaign = campaign.parse()?;
        let run = "run.fixture".parse()?;
        let key = AcquisitionRunKey {
            plan: &plan,
            plan_digest,
            campaign: &campaign,
            run: &run,
        };
        record_acquisition_event(
            root,
            &key,
            AcquisitionEvent::Started {
                selection,
                expected_cases: &[expected_case.to_owned()],
            },
        )?;
        record_acquisition_event(root, &key, AcquisitionEvent::Publication(digest))?;
        eqm_runner::persist_evidence_result(root, &serde_json::to_vec(&bytes)?)?;
        record_acquisition_event(
            root,
            &key,
            AcquisitionEvent::Terminal(AcquisitionTerminal::Published(digest)),
        )?;
        Ok(digest)
    }

    #[cfg(unix)]
    #[test]
    fn check_reads_exact_stored_pass_stale_failure_and_insufficient_trust_without_execution()
    -> Result<(), Box<dyn Error>> {
        let now = eqm_application::host_evaluation_second()?;
        for (minimum, outcome, observed, expected_case, status) in [
            (
                "untrusted_local",
                "passed",
                now,
                "signupIdentifierDefaultsToEmail",
                "satisfied",
            ),
            (
                "untrusted_local",
                "passed",
                "1970-01-02T00:00:00Z".parse()?,
                "signupIdentifierDefaultsToEmail",
                "stale",
            ),
            (
                "untrusted_local",
                "failed",
                now,
                "signupIdentifierDefaultsToEmail",
                "failed",
            ),
            (
                "trusted_ci",
                "passed",
                now,
                "signupIdentifierDefaultsToEmail",
                "failed",
            ),
            ("untrusted_local", "passed", now, "another_case", "unknown"),
        ] {
            let repository = crate::test_support::example_repository()?;
            let root = repository.path();
            prepare_local_check(root, minimum)?;
            let digest = seed_local_check(
                root,
                outcome,
                observed,
                expected_case,
                "campaign.fixture",
                1,
            )?;
            let index = root.join(".eqm/store/index/evidence.sqlite3");
            let before = fs::read(&index)?;
            let ParseOutcome::Run(full) = parse(["check", "--format", "json"])? else {
                return Err("unexpected help".into());
            };
            let ParseOutcome::Run(filtered) = parse([
                "check",
                "--target",
                "android",
                "--unit",
                "account.create.signup.identifier",
                "--format",
                "json",
            ])?
            else {
                return Err("unexpected help".into());
            };
            let full = execute(full, root)?;
            let output = execute(filtered, root)?;
            assert_eq!(output.exit_code, full.exit_code);
            let result = &output.payload.json["result"];
            assert_eq!(
                result["obligation_counts"],
                full.payload.json["result"]["obligation_counts"]
            );
            if status == "satisfied" {
                assert_eq!(result["obligation_counts"]["satisfied"], 1);
                assert!(
                    !result["findings"]
                        .as_array()
                        .ok_or("findings")?
                        .iter()
                        .any(|item| item["evidence"] == digest.to_string())
                );
            } else {
                assert!(
                    result["findings"]
                        .as_array()
                        .ok_or("findings")?
                        .iter()
                        .any(|item| {
                            item["status"] == status && item["evidence"] == digest.to_string()
                        }),
                    "stored case {status} was not visible: {result}"
                );
            }
            assert_stored_matrix_views(root, status)?;
            let disposition = if minimum != "untrusted_local" {
                "insufficient_trust"
            } else {
                match status {
                    "stale" => "stale",
                    "unknown" => "rejected_context",
                    _ => "admitted",
                }
            };
            assert_stored_context_and_explanation(root, status, &digest.to_string(), disposition)?;
            assert_eq!(fs::read(index)?, before);
            assert!(!root.join("apps/android/runner-invoked").exists());
            assert!(!root.join("runner-invoked").exists());
        }
        Ok(())
    }

    #[cfg(unix)]
    fn assert_stored_context_and_explanation(
        root: &Path,
        status: &str,
        digest: &str,
        disposition: &str,
    ) -> Result<(String, String), Box<dyn Error>> {
        let ParseOutcome::Run(parsed) = parse([
            "context",
            "account.create.signup.identifier",
            "--target",
            "android",
            "--format",
            "json",
        ])?
        else {
            return Err("context fixture command".into());
        };
        let result = super::super::context::execute(parsed, root)?.payload.json["result"].clone();
        let obligations = result["obligations"]
            .as_array()
            .ok_or("context obligations")?;
        let [obligation] = obligations.as_slice() else {
            return Err("one scoped context obligation".into());
        };
        let reference = obligation["id"]
            .as_str()
            .ok_or("context obligation identity")?;
        let capture = result["authority"]["capture"]["identity"]
            .as_str()
            .ok_or("context capture identity")?;
        assert_eq!(obligation["status"], status);
        assert_eq!(
            obligation["evidence"],
            if disposition == "admitted" {
                serde_json::json!([digest])
            } else {
                serde_json::json!([])
            }
        );
        assert!(
            result["evidence"]["records"]
                .as_array()
                .ok_or("context evidence")?
                .iter()
                .any(|record| {
                    record["digest"] == digest
                        && record["disposition"] == disposition
                        && record["obligation"] == reference
                })
        );
        let ParseOutcome::Run(parsed) = parse([
            "explain",
            reference,
            "--capture",
            capture,
            "--format",
            "json",
        ])?
        else {
            return Err("obligation explanation fixture command".into());
        };
        let explained = super::super::explain::execute_workspace(parsed, root)?
            .payload
            .json;
        let detail: serde_json::Value = serde_json::from_str(
            explained["result"]["explanation"]
                .as_str()
                .ok_or("decision detail")?,
        )?;
        assert_eq!(&detail["obligation"], obligation);
        assert_eq!(detail["capture"], result["authority"]["capture"]);
        assert!(
            detail["observations"]
                .as_array()
                .ok_or("observation receipts")?
                .iter()
                .any(|receipt| {
                    receipt["digest"] == digest && receipt["disposition"] == disposition
                })
        );
        Ok((reference.to_owned(), capture.to_owned()))
    }

    #[cfg(unix)]
    fn assert_stored_matrix_views(root: &Path, status: &str) -> Result<(), Box<dyn Error>> {
        let unit = "account.create.signup.identifier";
        let row = format!("unit:{unit}");
        let run = |kind, filter: &[&str]| -> Result<serde_json::Value, Box<dyn Error>> {
            let ParseOutcome::Run(parsed) = parse(
                ["matrix", kind, "--unit", unit, "--format", "json"]
                    .into_iter()
                    .chain(filter.iter().copied()),
            )?
            else {
                return Err("matrix fixture request".into());
            };
            Ok(super::super::matrix::execute(parsed, root)?.payload.json["result"].clone())
        };
        let conformance = run("conformance", &["--target", "android"])?;
        let cell = conformance["cells"]
            .as_array()
            .ok_or("conformance cells")?
            .iter()
            .find(|cell| cell["row"] == row && cell["column"] == "target:android")
            .ok_or("Android conformance cell")?;
        assert_eq!(cell["status"], status);
        assert_eq!(cell["obligations"].as_array().map(Vec::len), Some(1));
        let evidence = run("evidence", &[])?;
        let selected = run("evidence", &["--target", "android"])?;
        let cell = evidence["cells"]
            .as_array()
            .ok_or("evidence cells")?
            .iter()
            .find(|cell| cell["row"] == row && cell["column"] == "facet:behavior")
            .ok_or("behavior evidence cell")?;
        assert_eq!(cell["obligations"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            cell["status"],
            if status == "satisfied" {
                "missing"
            } else {
                status
            }
        );
        assert!(
            selected["cells"]
                .as_array()
                .ok_or("filtered evidence cells")?
                .contains(cell)
        );
        let cohort = run("equivalence", &[])?;
        assert_eq!(cohort, run("equivalence", &["--target", "android"])?);
        assert_eq!(cohort["cells"][0]["status"], "unknown");
        assert_eq!(
            cohort["cells"][0]["obligations"].as_array().map(Vec::len),
            Some(2)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn check_uses_current_context_before_treating_campaigns_as_ambiguous()
    -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        prepare_local_check(root, "untrusted_local")?;
        let now = eqm_application::host_evaluation_second()?;
        let case = "signupIdentifierDefaultsToEmail";
        let old = seed_local_check(root, "failed", now, case, "campaign.old", 1)?;
        let old_foreign = seed_local_check(
            root,
            "passed",
            now,
            "another_case",
            "campaign.old_foreign",
            1,
        )?;
        fixture_git(
            root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "new source",
            ],
        )?;
        let ParseOutcome::Run(parsed) = parse(["check", "--format", "json"])? else {
            return Err("unexpected help".into());
        };
        let historical = execute(parsed.clone(), root)?.payload.json;
        assert!(
            historical["result"]["findings"]
                .as_array()
                .ok_or("findings")?
                .iter()
                .any(|finding| finding["status"] == "stale"
                    && finding["evidence"] == old.to_string())
        );
        assert!(
            !historical["result"]["findings"]
                .as_array()
                .ok_or("findings")?
                .iter()
                .any(|finding| finding["evidence"] == old_foreign.to_string())
        );
        seed_local_check(
            root,
            "failed",
            now,
            "another_case",
            "campaign.foreign_case",
            1,
        )?;
        seed_local_check(root, "passed", now, case, "campaign.foreign_count", 2)?;
        let current_digest = seed_local_check(root, "passed", now, case, "campaign.current", 1)?;
        let current = execute(parsed.clone(), root)?.payload.json;
        assert_eq!(current["result"]["obligation_counts"]["satisfied"], 1);
        let (reference, capture) = assert_stored_context_and_explanation(
            root,
            "satisfied",
            &current_digest.to_string(),
            "admitted",
        )?;
        let competing = seed_local_check(root, "failed", now, case, "campaign.competing", 1)?;
        let ParseOutcome::Run(foreign) = parse(["explain", &reference, "--capture", &capture])?
        else {
            return Err("superseded capture test request".into());
        };
        match super::super::explain::execute_workspace(foreign, root) {
            Ok(_) => return Err("a superseded capture returned a different decision".into()),
            Err(error) => assert_eq!(
                error.to_string(),
                "captured development evaluation is unavailable for the current inputs"
            ),
        }
        let ambiguous = execute(parsed, root)?.payload.json;
        assert!(
            ambiguous["result"]["obligation_counts"]
                .get("satisfied")
                .is_none()
        );
        let findings = ambiguous["result"]["findings"]
            .as_array()
            .ok_or("findings")?;
        assert!(findings.iter().any(|finding| {
            finding["status"] == "unknown"
                && finding["obligation"]
                    .as_str()
                    .is_some_and(|reference| reference.starts_with("eqm:v2:obligation:"))
                && finding["evidence"]
                    .as_str()
                    .is_some_and(|value| value != old.to_string())
        }));
        assert_ne!(old, competing);
        assert_stored_context_and_explanation(
            root,
            "unknown",
            &competing.to_string(),
            "ambiguous",
        )?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn capture_distinguishes_receipts_of_the_same_published_original() -> Result<(), Box<dyn Error>>
    {
        use eqm_application::storage::sqlite::StoreEvidenceIndex;
        use eqm_application::storage::{StoreLocation, initialize_store_roots};

        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        prepare_local_check(root, "untrusted_local")?;
        let now = eqm_application::host_evaluation_second()?;
        let case = "signupIdentifierDefaultsToEmail";
        let first = seed_local_check(root, "passed", now, case, "campaign.original", 1)?;
        let (reference, capture) = assert_stored_context_and_explanation(
            root,
            "satisfied",
            &first.to_string(),
            "admitted",
        )?;
        let rejected = seed_local_check(
            root,
            "passed",
            now,
            "different_case",
            "campaign.rejected",
            1,
        )?;
        assert_eq!(first, rejected);
        let (_, overlap_capture) = assert_stored_context_and_explanation(
            root,
            "satisfied",
            &first.to_string(),
            "admitted",
        )?;
        let ParseOutcome::Run(prior) =
            parse(["explain", &reference, "--capture", &overlap_capture])?
        else {
            return Err("initial receipt fixture command".into());
        };
        let output = super::super::explain::execute_workspace(prior, root)?
            .payload
            .json;
        let detail: serde_json::Value = serde_json::from_str(
            output["result"]["explanation"]
                .as_str()
                .ok_or("receipt detail")?,
        )?;
        let receipts = detail["observations"]
            .as_array()
            .ok_or("exact receipt audit")?;
        for (campaign, disposition) in [
            ("campaign.original", "admitted"),
            ("campaign.rejected", "rejected_context"),
        ] {
            assert!(receipts.iter().any(|receipt| {
                receipt["digest"] == first.to_string()
                    && receipt["campaign"] == campaign
                    && receipt["disposition"] == disposition
            }));
        }

        let replacement = seed_local_check(root, "passed", now, case, "campaign.replacement", 1)?;
        assert_eq!(first, replacement);
        let store = initialize_store_roots(StoreLocation::Development { repository: root })?;
        let mut index = StoreEvidenceIndex::open(&store)?;
        index.select_campaign(&"local.fixture".parse()?, &"campaign.replacement".parse()?)?;
        drop(index);
        let ParseOutcome::Run(old) = parse(["explain", &reference, "--capture", &capture])? else {
            return Err("replaced receipt fixture command".into());
        };
        match super::super::explain::execute_workspace(old, root) {
            Ok(_) => return Err("receipt substitution retained the original capture".into()),
            Err(error) => assert_eq!(
                error.to_string(),
                "captured development evaluation is unavailable for the current inputs"
            ),
        }
        let (after_reference, _) = assert_stored_context_and_explanation(
            root,
            "satisfied",
            &replacement.to_string(),
            "admitted",
        )?;
        assert_eq!(reference, after_reference);
        Ok(())
    }

    const V2_SHARED_WORKSPACE: &str = r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v2/manifest/workspace.schema.json"

contract_sources = ["eqm/contracts/**/*.toml"]
binding_sources = ["eqm/bindings/**/*.toml"]
policy_sources = ["eqm/policies/**/*.toml"]
profile_sources = ["eqm/profiles/**/*.toml"]
runner_sources = ["eqm/runners/**/*.toml"]
waiver_sources = ["eqm/waivers/**/*.toml"]

[targets.android]
root = "apps/android"
platform = "android"
framework = "compose"
source_components = ["shared.ui"]
owners = ["owner://team/android"]

[targets.ios]
root = "apps/ios"
platform = "ios"
framework = "swiftui"
owners = ["owner://team/ios"]

[source_components."shared.ui"]
roots = ["shared/ui"]
owners = ["owner://team/shared"]
dependencies = []
"#;

    fn shared_binding(path: &str) -> String {
        format!(
            r#"schema = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/binding.schema.json"
id = "binding.android.shared"
revision = 1
owners = ["owner://team/android"]
target = "android"
unit = "account.create.signup.identifier"

[[artifacts]]
id = "shared_view"
role = "view"
path = "{path}"
surface = "account.create.signup.identifier"

[[exposures]]
surface = "account.create.signup.identifier"
state = "required"
route = "signup"

[[evidence]]
id = "shared_behavior"
kind = "test"
requirements = ["account.create.signup.identifier#email_default"]
facets = ["behavior"]
runner = "runner.android"

[evidence.selector]
kind = "test"
framework = "junit"
test_id = "sharedView"
"#
        )
    }

    fn shared_workspace(binding_path: &str) -> Result<tempfile::TempDir, Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        fs::write(root.join("eqm.toml"), V2_SHARED_WORKSPACE)?;
        fs::create_dir_all(root.join("shared/ui"))?;
        fs::write(root.join("shared/ui/Shared.kt"), b"// shared\n")?;
        // Replace the shipped android binding with one whose artifact lives in
        // the declared shared component root, keeping one binding per
        // (target, unit) coordinate.
        let _ = fs::remove_file(root.join("eqm/bindings/android.auth_signup.toml"));
        fs::write(
            root.join("eqm/bindings/android.shared.toml"),
            shared_binding(binding_path),
        )?;
        Ok(repository)
    }

    fn structural_findings(
        execution: &CommandExecution,
    ) -> Result<Vec<serde_json::Value>, Box<dyn Error>> {
        let findings = execution.payload.json["result"]["findings"]
            .as_array()
            .ok_or("findings")?
            .iter()
            .filter(|finding| finding["diagnostic_code"] == "EQM-E0200")
            .cloned()
            .collect();
        Ok(findings)
    }

    #[test]
    fn structural_check_observes_shared_presence_without_echoing_roles()
    -> Result<(), Box<dyn Error>> {
        let repository = shared_workspace("shared/ui/Shared.kt")?;
        let ParseOutcome::Run(parsed) = parse(["check", "--format", "json", "--no-progress"])?
        else {
            return Err("unexpected help".into());
        };
        let execution = execute(parsed, repository.path())?;
        let findings = structural_findings(&execution)?;
        // Owned presence is independently observed, but authored roles cannot
        // satisfy role checks when no observer is configured.
        assert!(findings.iter().any(|finding| finding["obligation"]
            == "structure:binding.android.shared:shared_view"
            && finding["status"] == "unknown"));
        assert!(
            !execution.payload.json["diagnostics"]
                .as_array()
                .ok_or("diagnostics")?
                .iter()
                .any(
                    |diagnostic| diagnostic["message"].as_str().is_some_and(|message| message
                        .contains("structure:binding.android.shared:shared_view")
                        && (message.contains("OutsideTargetRoot") || message.contains("Missing")))
                )
        );
        Ok(())
    }

    #[test]
    fn structural_check_reports_missing_declared_shared_artifact() -> Result<(), Box<dyn Error>> {
        let repository = shared_workspace("shared/ui/Missing.kt")?;
        let ParseOutcome::Run(parsed) = parse(["check", "--format", "json", "--no-progress"])?
        else {
            return Err("unexpected help".into());
        };
        let execution = execute(parsed, repository.path())?;
        let findings = structural_findings(&execution)?;
        assert!(
            findings.iter().any(|finding| finding["obligation"]
                == "structure:binding.android.shared:shared_view"
                && finding["status"] == "failed"),
            "missing declared shared artifact must fail structurally: {findings:?}"
        );
        Ok(())
    }

    #[test]
    fn authored_service_role_cannot_make_present_file_structurally_satisfied()
    -> Result<(), Box<dyn Error>> {
        let repository = shared_workspace("shared/ui/Shared.kt")?;
        let binding = repository.path().join("eqm/bindings/android.shared.toml");
        fs::write(
            &binding,
            fs::read_to_string(&binding)?.replace("role = \"view\"", "role = \"service\""),
        )?;
        let ParseOutcome::Run(parsed) = parse(["check", "--format", "json", "--no-progress"])?
        else {
            return Err("parse".into());
        };
        let execution = execute(parsed, repository.path())?;
        assert_eq!(execution.exit_code, 1);
        assert!(structural_findings(&execution)?.iter().any(|finding| {
            finding["obligation"] == "structure:binding.android.shared:shared_view"
                && finding["status"] == "unknown"
        }));
        assert!(!repository.path().join(".eqm").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn structural_check_rejects_a_symlinked_artifact_ancestor() -> Result<(), Box<dyn Error>> {
        let repository = shared_workspace("shared/ui/alias/Service.kt")?;
        let external = tempfile::tempdir()?;
        fs::write(external.path().join("Service.kt"), b"external file")?;
        std::os::unix::fs::symlink(external.path(), repository.path().join("shared/ui/alias"))?;
        let ParseOutcome::Run(parsed) = parse(["check", "--format", "json", "--no-progress"])?
        else {
            return Err("parse".into());
        };
        let execution = execute(parsed, repository.path())?;
        assert_eq!(execution.exit_code, 1);
        assert!(
            execution.payload.json["diagnostics"]
                .as_array()
                .ok_or("diagnostics")?
                .iter()
                .any(|diagnostic| diagnostic["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("InvalidSymlink")))
        );
        assert_eq!(
            fs::read(external.path().join("Service.kt"))?,
            b"external file"
        );
        assert!(!repository.path().join(".eqm").exists());
        Ok(())
    }

    #[test]
    fn structural_check_rejects_undeclared_and_escaped_paths() -> Result<(), Box<dyn Error>> {
        // A path outside the checked closure is rejected at the real loading
        // boundary, not silently accepted by a structural helper.
        for path in ["unrelated/Path.kt", "../escape.kt"] {
            let repository = shared_workspace(path)?;
            let ParseOutcome::Run(parsed) = parse(["check", "--format", "json", "--no-progress"])?
            else {
                return Err("unexpected help".into());
            };
            assert!(
                execute(parsed, repository.path()).is_err(),
                "undeclared/escaped artifact path `{path}` must be rejected"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn structural_check_reports_invalid_artifact_symlink() -> Result<(), Box<dyn Error>> {
        let repository = shared_workspace("shared/ui/link.kt")?;
        std::os::unix::fs::symlink(
            repository.path().join("shared/ui/Shared.kt"),
            repository.path().join("shared/ui/link.kt"),
        )?;
        let ParseOutcome::Run(parsed) = parse(["check", "--format", "json", "--no-progress"])?
        else {
            return Err("unexpected help".into());
        };
        let execution = execute(parsed, repository.path())?;
        let findings = structural_findings(&execution)?;
        assert!(
            findings
                .iter()
                .any(|finding| finding["obligation"]
                    == "structure:binding.android.shared:shared_view"),
            "a forbidden artifact symlink must fail structurally: {findings:?}"
        );
        Ok(())
    }

    #[test]
    fn missing_end_to_end_scope_blocks_an_otherwise_empty_check() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        for artifact in [
            "apps/android/app/src/main/java/com/example/signup/SignupScreen.kt",
            "apps/ios/Signup/Sources/SignupView.swift",
        ] {
            let path = root.join(artifact);
            fs::create_dir_all(path.parent().ok_or("parent")?)?;
            fs::write(path, "// synthetic structural presence control\n")?;
        }
        // All per-target requirements are explicitly N/A; the active scene is
        // the only denominator contribution. No generated state or runner.
        for name in ["identifier", "otp_six_digits"] {
            let path = root.join(format!("eqm/contracts/participation.signup.{name}.toml"));
            fs::write(
                &path,
                fs::read_to_string(&path)?.replace("always = true", "always = false"),
            )?;
        }
        let ParseOutcome::Run(parsed) = parse(["check", "--format", "json", "--no-progress"])?
        else {
            return Err("parse".into());
        };
        let blocked = execute(parsed, root)?;
        assert_ne!(blocked.exit_code, 0);
        assert_eq!(
            blocked.payload.json["result"]["obligation_counts"]["missing"],
            serde_json::Value::Null
        );
        assert_eq!(
            blocked.payload.json["result"]["obligation_counts"]["unknown"],
            3
        );
        assert!(
            blocked.payload.json["diagnostics"]
                .as_array()
                .ok_or("diagnostics")?
                .iter()
                .any(|diagnostic| diagnostic["code"] == "EQM-E0501")
        );
        assert!(!root.join(".eqm").exists());
        // Same ingress removes the missing scenario only when applicability
        // is explicitly false. Unobserved structural roles remain Unknown.
        let path = root.join("eqm/contracts/auth.signup.otp.toml");
        fs::write(
            &path,
            fs::read_to_string(&path)?.replace(
                "facets = [\"behavior\"]",
                "facets = [\"behavior\"]\n[requirements.applicability]\nalways = false",
            ),
        )?;
        let ParseOutcome::Run(parsed) = parse(["check", "--format", "json", "--no-progress"])?
        else {
            return Err("parse".into());
        };
        let not_applicable = execute(parsed, root)?;
        assert_eq!(not_applicable.exit_code, 1);
        assert_eq!(
            not_applicable.payload.json["result"]["obligation_counts"]["unknown"],
            2
        );
        assert!(
            !not_applicable.payload.json["diagnostics"]
                .as_array()
                .ok_or("diagnostics")?
                .iter()
                .any(|diagnostic| diagnostic["code"] == "EQM-E0501")
        );
        assert!(
            structural_findings(&not_applicable)?
                .iter()
                .all(|finding| finding["status"] == "unknown")
        );
        assert!(!root.join(".eqm").exists());
        Ok(())
    }
}
