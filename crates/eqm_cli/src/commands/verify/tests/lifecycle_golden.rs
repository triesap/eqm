use super::*;
use crate::cli::ParsedCli;
use crate::commands::{check, context, doctor, matrix, obligations};
use eqm_application::{
    RoleObservation, RoleObservationError, RoleObservationRequest, StructuralRoleObserver,
};
use eqm_domain::ArtifactRole;
use eqm_protocol::{
    COMMAND_FAILURE_SCHEMA_V2, COMMAND_RESULT_SCHEMA_V2, CommandFailureCode,
    CommandFailureReportV2Dto, RESULT_SCHEMA_V2, VERIFICATION_RESULT_SCHEMA_V2,
};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt as _;

const UNIT: &str = "account.create.signup.identifier";
const TARGET: &str = "android";
const VIEW_PATH: &str = "apps/android/app/src/main/java/com/example/signup/SignupScreen.kt";
const VIEW_SOURCE: &[u8] = b"package com.example.signup\n\n@Composable\nfun SignupScreen() {}\n";
const VERIFY: [&str; 8] = [
    "verify",
    "--target",
    TARGET,
    "--unit",
    UNIT,
    "--format",
    "json",
    "--no-progress",
];

#[test]
fn mcp_resources_match_cli_evaluated_findings_and_context() -> Result<(), Box<dyn Error>> {
    type ContextReport = eqm_protocol::ReportEnvelope<
        eqm_protocol::ContextResultDto<Value, Value, Value, Value>,
        (),
        (),
    >;
    type FindingsReport = eqm_protocol::ReportEnvelope<eqm_protocol::CheckResultDto, (), ()>;
    for (minimum_trust, conformance, exit, status, disposition) in [
        ("untrusted_local", "conformant", 0, "satisfied", "admitted"),
        (
            "trusted_ci",
            "nonconformant",
            7,
            "failed",
            "insufficient_trust",
        ),
    ] {
        let repository = lifecycle_repository(minimum_trust, "passed")?;
        let root = repository.path();
        let published = acquire(root, "passed", conformance, exit)?;
        let before = snapshot_generated(root)?;

        let request = crate::session::SessionRequest::at(
            Default::default(),
            crate::cli::CommandName::McpServe,
            published.observed,
        );
        let workspace = crate::session::prepare(&request, root)?;
        let selection = eqm_application::PolicySelectionRequest::development(None, Vec::new());
        let default_mcp = eqm_mcp::PreparedMcpSession::new(&workspace, &selection);
        let decision = eqm_application::query::prepare_development_decision_with_observer(
            &workspace,
            &selection,
            Some(&FixtureRoleObserver),
        )?;
        let mcp = eqm_mcp::PreparedMcpSession::from_decision(decision);
        let context_uri = eqm_mcp::McpResourceUri::Context(eqm_domain::UnitId::new(UNIT)?);
        let context_resource = eqm_mcp::read_resource(&mcp, &context_uri)?;
        let findings_resource = eqm_mcp::read_resource(&mcp, &eqm_mcp::McpResourceUri::Findings)?;
        assert_eq!(context_resource.trust, eqm_mcp::ResourceTrust::Mixed);
        assert_eq!(findings_resource.trust, eqm_mcp::ResourceTrust::Mixed);
        let context_payload: Value = serde_json::from_str(&context_resource.text)?;
        let findings_payload: Value = serde_json::from_str(&findings_resource.text)?;
        assert_eq!(
            ContextReport::from_json(context_resource.text.as_bytes())?.to_json()?,
            context_resource.text.as_bytes()
        );
        assert_eq!(
            FindingsReport::from_json(findings_resource.text.as_bytes())?.to_json()?,
            findings_resource.text.as_bytes()
        );

        let mut cli_context = parsed(["--offline", "context", UNIT, "--format", "json"])?;
        cli_context.global.legacy_mcp_report = true;
        let cli_context = context::execute_at(cli_context, root, Some(published.observed))?;
        let default_context = eqm_mcp::read_resource(&default_mcp, &context_uri)?;
        assert_eq!(
            serde_json::from_str::<Value>(&default_context.text)?,
            cli_context.payload.json
        );
        for field in ["obligations", "evidence", "waivers", "product_data"] {
            assert_eq!(
                context_payload["result"][field],
                cli_context.payload.json["result"][field]
            );
        }
        let mut cli_check = parsed(["--offline", "check", "--format", "json"])?;
        cli_check.global.legacy_mcp_report = true;
        let cli_check = check::execute_at(
            cli_check,
            root,
            Some(published.observed),
            Some(&FixtureRoleObserver),
        )?;
        assert_eq!(findings_payload["result"], cli_check.payload.json["result"]);
        assert_eq!(
            findings_payload["diagnostics"],
            cli_check.payload.json["diagnostics"]
        );
        assert_eq!(
            findings_payload["context"]["evaluated_at"],
            published.observed.to_string()
        );
        assert_eq!(
            findings_payload["context"]["profiles"],
            context_payload["context"]["profiles"]
        );
        assert_eq!(cli_check.exit_code, u8::from(disposition != "admitted"));

        let result = &context_payload["result"];
        assert_eq!(result["obligations"][0]["status"], status);
        assert!(
            result["evidence"]["records"]
                .as_array()
                .ok_or("evidence records")?
                .iter()
                .any(|receipt| receipt["digest"] == published.digest
                    && receipt["disposition"] == disposition
                    && receipt["trust"] == "untrusted_local")
        );
        assert_eq!(result["waivers"]["records"], json!([]));
        if disposition == "admitted" {
            assert_eq!(findings_payload["result"]["status"], "ok");
            assert_eq!(findings_payload["result"]["findings"], json!([]));
        } else {
            assert_eq!(findings_payload["result"]["status"], "error");
            assert!(
                findings_payload["result"]["findings"]
                    .as_array()
                    .ok_or("blocking findings")?
                    .iter()
                    .any(
                        |finding| finding["obligation"] == result["obligations"][0]["id"]
                            && finding["status"] == status
                    )
            );
        }
        assert_eq!(snapshot_generated(root)?, before);
    }
    Ok(())
}

#[test]
fn mcp_findings_distinguish_unmatched_blank_and_not_applicable_scope() -> Result<(), Box<dyn Error>>
{
    let repository = lifecycle_repository("untrusted_local", "passed")?;
    let root = repository.path();
    let request = crate::session::SessionRequest::at(
        Default::default(),
        crate::cli::CommandName::McpServe,
        "2026-08-07T12:00:00Z".parse()?,
    );
    let findings =
        |expected_reason: Option<eqm_engine::UnresolvedReason>| -> Result<Value, Box<dyn Error>> {
            let workspace = crate::session::prepare(&request, root)?;
            let selection = eqm_application::PolicySelectionRequest::development(None, Vec::new());
            let decision = eqm_application::query::prepare_development_decision_with_observer(
                &workspace,
                &selection,
                Some(&FixtureRoleObserver),
            )?;
            let derived = decision.scope().derivation();
            assert!(derived.obligations.is_empty());
            match expected_reason {
                Some(reason) => {
                    assert!(!derived.unresolved.is_empty());
                    assert!(derived.unresolved.iter().all(|row| row.reason == reason));
                }
                None => assert!(derived.unresolved.is_empty()),
            }
            let mcp = eqm_mcp::PreparedMcpSession::from_decision(decision);
            let resource = eqm_mcp::read_resource(&mcp, &eqm_mcp::McpResourceUri::Findings)?;
            Ok(serde_json::from_str::<Value>(&resource.text)?["result"].clone())
        };
    let surface = root.join("eqm/contracts/auth.signup.identifier.toml");
    let contract = fs::read_to_string(&surface)?;
    fs::write(
        &surface,
        format!("{contract}\n[requirements.applicability]\nalways = false\n"),
    )?;
    let inapplicable = findings(Some(eqm_engine::UnresolvedReason::NotApplicable))?;
    assert_eq!(inapplicable["status"], "ok");
    assert_eq!(inapplicable["obligation_counts"]["not_applicable"], 1);
    assert_eq!(inapplicable["findings"], json!([]));

    fs::write(
        &surface,
        contract.replace("level = \"required\"", "level = \"optional\""),
    )?;
    let policy = root.join("eqm/policies/consumer.critical_flow.toml");
    let policy_source = fs::read_to_string(&policy)?;
    fs::write(
        &policy,
        policy_source.replace(&format!("units = [\"{UNIT}\"]"), "risk_classes = [\"low\"]"),
    )?;
    let unmatched = findings(Some(eqm_engine::UnresolvedReason::UnmatchedPolicy))?;
    assert_eq!(unmatched["status"], "partial");
    assert_eq!(unmatched["obligation_counts"], json!({}));
    assert_eq!(unmatched["findings"], json!([]));
    let cli = check::execute_at(
        parsed(["check"])?,
        root,
        Some("2026-08-07T12:00:00Z".parse()?),
        Some(&FixtureRoleObserver),
    )?;
    assert_eq!(cli.exit_code, 0);
    assert_eq!(cli.payload.json["result"]["status"], "partial");
    assert_eq!(
        cli.payload.human,
        "check incomplete because no policy coordinates were evaluated"
    );

    for path in [
        "eqm/contracts/auth.signup.toml",
        "eqm/contracts/auth.signup.identifier.toml",
        "eqm/contracts/participation.signup.identifier.toml",
        "eqm/bindings/android.auth_signup.toml",
        "eqm/waivers/android.signup_email.toml",
    ] {
        fs::remove_file(root.join(path))?;
    }
    let blank = findings(None)?;
    assert_eq!(blank["status"], "partial");
    assert_eq!(blank["obligation_counts"], json!({}));
    assert_eq!(blank["findings"], json!([]));
    let workspace = crate::session::prepare(&request, root)?;
    let selection = eqm_application::PolicySelectionRequest::development(None, Vec::new());
    let mcp = eqm_mcp::PreparedMcpSession::new(&workspace, &selection);
    let tool = crate::commands::mcp::CliReadToolHandler::new(root, &mcp, &request);
    assert!(matches!(
        eqm_mcp::call_read_tool(&tool, "eqm_check", &json!({})),
        Err(eqm_mcp::McpToolError::Command {
            code: eqm_protocol::CommandFailureCode::InvalidRequest,
            ..
        })
    ));
    assert!(!root.join(".eqm").exists());
    Ok(())
}

#[test]
fn mcp_snapshot_retains_checked_evidence_after_store_moves() -> Result<(), Box<dyn Error>> {
    let repository = lifecycle_repository("untrusted_local", "passed")?;
    let root = repository.path();
    let published = acquire(root, "passed", "conformant", 0)?;
    let request = crate::session::SessionRequest::at(
        crate::cli::GlobalOptions {
            offline: true,
            ..Default::default()
        },
        crate::cli::CommandName::McpServe,
        published.observed,
    );
    let workspace = crate::session::prepare(&request, root)?;
    let selection = eqm_application::PolicySelectionRequest::development(None, Vec::new());
    let mcp = eqm_mcp::PreparedMcpSession::new(&workspace, &selection);
    let handler = crate::commands::mcp::CliReadToolHandler::new(root, &mcp, &request);
    let tool_calls = [
        ("eqm_context", json!({"unit":UNIT})),
        ("eqm_check", json!({})),
        ("eqm_matrix", json!({"kind":"evidence","unit":UNIT})),
    ];
    let tool_results = tool_calls
        .iter()
        .map(|(name, input)| eqm_mcp::call_read_tool(&handler, name, input))
        .collect::<Result<Vec<_>, _>>()?;
    let mut cli_context = parsed(["--offline", "context", UNIT])?;
    let mut cli_check = parsed(["--offline", "check"])?;
    let mut cli_matrix = parsed(["--offline", "matrix", "evidence", "--unit", UNIT])?;
    for cli in [&mut cli_context, &mut cli_check, &mut cli_matrix] {
        cli.global.legacy_mcp_report = true;
    }
    for (tool, cli) in tool_results.iter().zip([
        context::execute_at(cli_context, root, Some(published.observed))?,
        check::execute_at(cli_check, root, Some(published.observed), None)?,
        matrix::execute_at(cli_matrix, root, Some(published.observed))?,
    ]) {
        assert_eq!(
            tool.structured_content["result"],
            cli.payload.json["result"]
        );
        assert_eq!(
            tool.structured_content["diagnostics"],
            cli.payload.json["diagnostics"]
        );
    }
    let decision = mcp.decision().map_err(ToString::to_string)?;
    let uris = [
        eqm_mcp::McpResourceUri::Workspace,
        eqm_mcp::McpResourceUri::Context(eqm_domain::UnitId::new(UNIT)?),
        eqm_mcp::McpResourceUri::Findings,
    ];
    let resources = uris
        .iter()
        .map(|uri| eqm_mcp::read_resource(&mcp, uri))
        .collect::<Result<Vec<_>, _>>()?;
    let capture = decision.capture().clone();
    let digest = published.digest.parse()?;
    let explanation = decision
        .scope()
        .universe()
        .coordinates()
        .iter()
        .filter_map(|key| decision.explain(key))
        .find(|explanation| {
            explanation
                .observations
                .is_some_and(|receipts| receipts.keys().any(|receipt| receipt.digest == digest))
        })
        .ok_or("snapshot should retain the checked original")?;
    let reference = explanation.reference;

    fs::rename(root.join(".eqm"), root.join("displaced-store"))?;
    let fresh = eqm_application::query::prepare_development_decision(&workspace, &selection)?;
    assert_ne!(fresh.capture()["identity"], capture["identity"]);
    let current = mcp.decision().map_err(ToString::to_string)?;
    assert!(std::ptr::eq(decision, current));
    assert_eq!(current.capture(), &capture);
    assert!(
        current
            .explain_reference(&reference)
            .and_then(|explanation| explanation.observations)
            .is_some_and(|receipts| receipts
                .iter()
                .any(|(receipt, disposition)| receipt.digest == digest
                    && disposition.as_str() == "admitted"))
    );
    for (uri, before) in uris.iter().zip(resources) {
        assert_eq!(eqm_mcp::read_resource(&mcp, uri)?, before);
    }
    for ((name, input), before) in tool_calls.iter().zip(tool_results) {
        assert_eq!(eqm_mcp::call_read_tool(&handler, name, input)?, before);
    }
    assert!(!root.join(".eqm").exists());
    Ok(())
}

#[test]
fn actual_cli_evidence_lifecycle_matches_reviewed_views() -> Result<(), Box<dyn Error>> {
    let mut golden = BTreeMap::new();
    let passing = lifecycle_repository("untrusted_local", "passed")?;
    let root = passing.path();
    let absent: UtcInstant = "2026-08-07T12:00:00Z".parse()?;
    let missing = read_views(root, absent, "missing", None)?;
    assert!(!root.join(".eqm").exists());
    golden.insert("missing", missing);
    golden.insert(
        "invalid_execution_scope",
        assert_execution_scope_errors(root)?,
    );
    golden.insert("unresolved_scope", unresolved_scope(absent)?);

    let published = acquire(root, "passed", "conformant", 0)?;
    let admitted = read_views(
        root,
        published.observed,
        "satisfied",
        Some((&published.digest, "admitted")),
    )?;
    let stale_time = UtcInstant::from_unix_parts(published.observed.unix_seconds() + 172_800, 0)?;
    let stale = read_views(
        root,
        stale_time,
        "stale",
        Some((&published.digest, "stale")),
    )?;
    golden.insert(
        "passed",
        json!({"verify": published.result, "views": admitted}),
    );
    golden.insert("stale", stale);

    let failing = lifecycle_repository("untrusted_local", "failed")?;
    let published = acquire(failing.path(), "failed", "nonconformant", 1)?;
    let views = read_views(
        failing.path(),
        published.observed,
        "failed",
        Some((&published.digest, "admitted")),
    )?;
    golden.insert(
        "failed",
        json!({"verify": published.result, "views": views}),
    );

    let higher_trust = lifecycle_repository("trusted_ci", "passed")?;
    let published = acquire(higher_trust.path(), "passed", "nonconformant", 7)?;
    let views = read_views(
        higher_trust.path(),
        published.observed,
        "failed",
        Some((&published.digest, "insufficient_trust")),
    )?;
    golden.insert(
        "insufficient_trust",
        json!({"verify": published.result, "views": views}),
    );

    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/signup/goldens/evidence-lifecycle.json");
    let actual = format!("{}\n", serde_json::to_string_pretty(&golden)?);
    if std::env::var_os("EQM_UPDATE_GOLDENS").is_some() {
        fs::write(path, actual)?;
    } else {
        assert_eq!(actual, fs::read_to_string(path)?);
    }
    Ok(())
}

fn lifecycle_repository(trust: &str, outcome: &str) -> Result<tempfile::TempDir, Box<dyn Error>> {
    let repository = crate::test_support::example_repository()?;
    let root = repository.path();
    let contracts = root.join("eqm/contracts");
    let journey_path = contracts.join("auth.signup.toml");
    let journey = fs::read_to_string(&journey_path)?;
    let (identifier_only, _) = journey
        .split_once("[[transitions]]")
        .ok_or("signup journey transition")?;
    fs::write(
        journey_path,
        identifier_only.replace(", \"account.create.signup.otp\"", ""),
    )?;
    for name in [
        "auth.signup.otp.toml",
        "participation.signup.otp_advance.toml",
        "participation.signup.otp_six_digits.toml",
    ] {
        fs::remove_file(contracts.join(name))?;
    }
    let participation_path = contracts.join("participation.signup.identifier.toml");
    let participation = fs::read_to_string(&participation_path)?;
    fs::write(
        participation_path,
        participation.replace("[\"android\", \"ios\"]", "[\"android\"]"),
    )?;
    fs::remove_file(root.join("eqm/bindings/ios.auth_signup.toml"))?;
    let policy = root.join("eqm/policies/consumer.critical_flow.toml");
    let configured = fs::read_to_string(&policy)?
        .replace(
            "required_targets = [\"android\", \"ios\"]",
            "required_targets = [\"android\"]",
        )
        .replace(
            "minimum_trust = \"trusted_ci\"",
            &format!("minimum_trust = \"{trust}\""),
        )
        .replace(
            "risk_classes = [\"high\", \"critical\"]",
            &format!("units = [\"{UNIT}\"]"),
        );
    fs::write(policy, configured)?;
    let script = root.join("apps/android/gradlew");
    fs::create_dir_all(script.parent().ok_or("fixture runner parent")?)?;
    fs::write(
        &script,
        b"#!/bin/sh\n/bin/cat fixture-result.json > \"$5\"\n",
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
    let view = root.join(VIEW_PATH);
    fs::create_dir_all(view.parent().ok_or("fixture signup view parent")?)?;
    fs::write(view, VIEW_SOURCE)?;
    let observed = "2026-08-07T12:00:00Z";
    let result = json!({
        "schema": eqm_protocol::TEST_RESULT_SCHEMA.to_string(),
        "selector": {"kind":"test", "framework":"junit", "test_id":"signupIdentifierDefaultsToEmail", "suite":null},
        "attempts": [{"number":1,"outcome":outcome,"started_at":observed,"finished_at":observed,"message":null}],
        "counts":{"selected":1,"passed":u8::from(outcome == "passed"),"failed":u8::from(outcome == "failed"),"skipped":0,"filtered":0,"quarantined":0},
        "started_at":observed,"finished_at":observed,"attachments":[]
    });
    fs::write(
        root.join("apps/android/fixture-result.json"),
        serde_json::to_vec(&result)?,
    )?;
    initialize_fixture_git(root)?;
    Ok(repository)
}

struct FixtureRoleObserver;

impl StructuralRoleObserver for FixtureRoleObserver {
    fn observe_roles(
        &self,
        request: &RoleObservationRequest,
    ) -> Result<RoleObservation, RoleObservationError> {
        let bytes = eqm_manifest::confined::read_confined(
            request.repository_root(),
            Path::new(request.path().as_str()),
            256,
        )
        .map_err(|_| RoleObservationError::Unavailable)?;
        if request.path().as_str() != VIEW_PATH || bytes != VIEW_SOURCE {
            return Err(RoleObservationError::Unavailable);
        }
        Ok(RoleObservation::new(
            request.path().clone(),
            BTreeSet::from([ArtifactRole::View]),
        ))
    }
}

struct Published {
    digest: String,
    observed: UtcInstant,
    result: Value,
}

fn acquire(
    root: &Path,
    outcome: &str,
    conformance: &str,
    exit: u8,
) -> Result<Published, Box<dyn Error>> {
    let program = "apps/android/gradlew";
    let bytes = fs::read(root.join(program))?;
    let host = fixture_host(root, "apps/android", "runner.android", program, &bytes)?;
    let approval = fixture_approval(VERIFY, root, &host)?;
    assert!(!root.join(".eqm").exists());
    let command = execute_with_host(parsed(VERIFY)?, root, Some(&host), Some(&approval), None)?;
    let validator = crate::test_support::schema_validator(VERIFICATION_RESULT_SCHEMA_V2)?;
    assert!(
        validator.is_valid(&command.payload.json),
        "{}",
        command.payload.json
    );
    let result = &command.payload.json["result"];
    assert_eq!(command.exit_code, exit, "{}", command.payload.json);
    assert_eq!(result["acquisition"]["selected"], 1);
    assert_eq!(result["acquisition"]["published"], 1);
    assert_eq!(result["acquisition"]["outcomes"][outcome], 1);
    assert_eq!(result["conformance"]["status"], conformance);
    let digest = result["evidence_results"][0]
        .as_str()
        .ok_or("published result digest")?;
    let mut remaining = MAX_RESULT_BYTES;
    let original =
        eqm_runner::read_published_result_bounded(root, digest.parse()?, &mut remaining)?;
    let observed = original.observed_at.parse()?;
    let delivery = if exit == 0 {
        assert_output_failure_retains_original(root, &command, digest, observed)?
    } else {
        Value::Null
    };
    Ok(Published {
        digest: digest.to_owned(),
        observed,
        result: json!({
            "exit": exit,
            "acquisition": result["acquisition"],
            "conformance": result["conformance"],
            "delivery_failure": delivery,
        }),
    })
}

fn assert_execution_scope_errors(root: &Path) -> Result<Value, Box<dyn Error>> {
    let validator = crate::test_support::schema_validator(COMMAND_FAILURE_SCHEMA_V2)?;
    let mut reports = BTreeMap::new();
    for (label, target, unit, expected) in [
        (
            "misspelled_target",
            "andorid",
            UNIT,
            AcquisitionError::UnknownTarget,
        ),
        (
            "misspelled_unit",
            TARGET,
            "account.create.signup.identifer",
            AcquisitionError::UnknownUnit,
        ),
        (
            "known_empty_target",
            "ios",
            UNIT,
            AcquisitionError::EmptySelection,
        ),
    ] {
        let error = execute(
            parsed([
                "verify", "--target", target, "--unit", unit, "--format", "json",
            ])?,
            root,
        )
        .err()
        .ok_or("invalid acquisition scope executed")?;
        assert_eq!(error.downcast_ref::<AcquisitionError>(), Some(&expected));
        let report =
            crate::failure::execution_failure(crate::cli::CommandName::Verify, error.as_ref());
        let bytes = report.to_json()?;
        assert!(validator.is_valid(&serde_json::from_slice(&bytes)?));
        assert_eq!(report.error.code, CommandFailureCode::InvalidRequest);
        assert_eq!(report.error.exit_code, 5);
        assert!(report.error.committed_evidence.is_empty());
        assert!(!root.join(".eqm").exists());
        reports.insert(label, json!({"code":report.error.code, "message":report.error.message, "exit":report.error.exit_code}));
    }
    Ok(serde_json::to_value(reports)?)
}

fn unresolved_scope(at: UtcInstant) -> Result<Value, Box<dyn Error>> {
    let repository = crate::test_support::example_repository()?;
    let root = repository.path();
    let full =
        obligations::execute_at(parsed(["obligations", "--format", "json"])?, root, Some(at))?;
    let otp = "account.create.signup.otp";
    let filtered = obligations::execute_at(
        parsed(["obligations", "--unit", otp, "--format", "json"])?,
        root,
        Some(at),
    )?;
    let validator = crate::test_support::schema_validator(RESULT_SCHEMA_V2)?;
    for view in [&full, &filtered] {
        assert_eq!(view.exit_code, 0, "{}", view.payload.json);
        assert!(validator.is_valid(&view.payload.json));
    }
    let complete = &full.payload.json["result"];
    let visible = &filtered.payload.json["result"];
    assert_eq!(visible["denominator"], complete["denominator"]);
    assert!(
        complete["denominator"]["unresolved"]
            .as_u64()
            .is_some_and(|count| count > 0)
    );
    let reasons = visible["records"]
        .as_array()
        .ok_or("filtered records")?
        .iter()
        .filter(|record| record["kind"] == "unresolved" && record["unit"] == otp)
        .map(|record| record["reason"].as_str().ok_or("scope reason"))
        .collect::<Result<BTreeSet<_>, _>>()?;
    assert!(reasons.contains("missing_scope_authority"), "{visible}");
    assert!(!root.join(".eqm").exists());
    Ok(
        json!({"denominator":complete["denominator"],"filtered_count":visible["returned_count"],"reasons":reasons}),
    )
}

fn assert_output_failure_retains_original(
    root: &Path,
    command: &CommandExecution,
    digest: &str,
    at: UtcInstant,
) -> Result<Value, Box<dyn Error>> {
    let before = snapshot_generated(root)?;
    let sink = crate::renderer::prepare_explicit_output(&root.join("apps"))?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut progress = crate::renderer::StderrReporter::new(&mut stderr, true);
    let exit = crate::failure::finish_command(
        crate::cli::CommandName::Verify,
        crate::cli::OutputFormat::Json,
        CommandExecution {
            payload: command.payload.clone(),
            exit_code: command.exit_code,
        },
        Some(&sink),
        &mut stdout,
        &mut progress,
    );
    assert_eq!(exit, 6);
    let validator = crate::test_support::schema_validator(COMMAND_FAILURE_SCHEMA_V2)?;
    assert!(validator.is_valid(&serde_json::from_slice(&stdout)?));
    let failure = CommandFailureReportV2Dto::from_json(&stdout)?;
    assert_eq!(failure.error.code, CommandFailureCode::OutputFailed);
    assert_eq!(
        failure.error.committed_evidence.first().map(String::as_str),
        Some(digest)
    );
    assert_eq!(failure.error.committed_evidence.len(), 1);
    // The normal context read reopens the stored acquisition index and
    // resolves the receipt back to the original after delivery has failed.
    let retrieved = context::execute_at(
        parsed(["context", UNIT, "--target", TARGET, "--format", "json"])?,
        root,
        Some(at),
    )?;
    assert!(
        retrieved.payload.json["result"]["evidence"]["records"]
            .as_array()
            .ok_or("retained receipts")?
            .iter()
            .any(|receipt| receipt["digest"] == digest && receipt["disposition"] == "admitted")
    );
    assert_eq!(snapshot_generated(root)?, before);
    Ok(
        json!({"code":failure.error.code,"exit":exit,"retained_originals":failure.error.committed_evidence.len(),"discoverable":true}),
    )
}

fn read_views(
    root: &Path,
    at: UtcInstant,
    status: &str,
    evidence: Option<(&str, &str)>,
) -> Result<Value, Box<dyn Error>> {
    let before = snapshot_generated(root)?;
    let query =
        obligations::execute_at(parsed(["obligations", "--format", "json"])?, root, Some(at))?;
    let hidden = obligations::execute_at(
        parsed(["obligations", "--target", "ios", "--format", "json"])?,
        root,
        Some(at),
    )?;
    let report = &query.payload.json["result"];
    assert_eq!(query.exit_code, 0, "{}", query.payload.json);
    assert_eq!(hidden.exit_code, 0, "{}", hidden.payload.json);
    assert_eq!(
        hidden.payload.json["result"]["denominator"],
        report["denominator"]
    );
    let records = report["records"].as_array().ok_or("obligation records")?;
    let obligation = records
        .iter()
        .find(|record| record["coordinate"]["unit"] == UNIT)
        .ok_or("identifier obligation")?;
    let reference = obligation["reference"]
        .as_str()
        .ok_or("obligation reference")?;
    assert_eq!(obligation["state"], "pending");
    assert!(
        hidden.payload.json["result"]["records"]
            .as_array()
            .ok_or("filtered records")?
            .iter()
            .all(|record| record["reference"] != reference)
    );

    let view = |kind| parsed([kind, "--unit", UNIT, "--target", TARGET, "--format", "json"]);
    let observer = FixtureRoleObserver;
    let checked = check::execute_at(view("check")?, root, Some(at), Some(&observer))?;
    let full_check = check::execute_at(
        parsed(["check", "--format", "json"])?,
        root,
        Some(at),
        Some(&observer),
    )?;
    let matrix = matrix::execute_at(
        parsed([
            "matrix",
            "conformance",
            "--unit",
            UNIT,
            "--target",
            TARGET,
            "--format",
            "json",
        ])?,
        root,
        Some(at),
    )?;
    let context = context::execute_at(
        parsed(["context", UNIT, "--target", TARGET, "--format", "json"])?,
        root,
        Some(at),
    )?;
    let doctor = doctor::execute(parsed(["doctor", "--format", "json"])?, root)?;
    assert_eq!(doctor.exit_code, 0, "{}", doctor.payload.json);
    assert_eq!(doctor.payload.json["result"]["status"], "ok");
    let query_schema = crate::test_support::schema_validator(RESULT_SCHEMA_V2)?;
    assert!(query_schema.is_valid(&query.payload.json));
    assert!(query_schema.is_valid(&hidden.payload.json));
    let result_schema = crate::test_support::schema_validator(COMMAND_RESULT_SCHEMA_V2)?;
    assert!(result_schema.is_valid(&doctor.payload.json));
    let time = at.to_string();
    assert_eq!(query.payload.json["context"]["evaluated_at"], time);
    assert_eq!(
        query.payload.json["context"]["semantic_graph_digest"],
        checked.payload.json["workspace_digest"]
    );
    for result in [&checked, &full_check, &matrix, &context] {
        assert!(
            result_schema.is_valid(&result.payload.json),
            "{}",
            result.payload.json
        );
        assert_eq!(result.payload.json["context"]["evaluated_at"], time);
        assert_eq!(
            result.payload.json["workspace_digest"],
            checked.payload.json["workspace_digest"]
        );
    }
    let checked_result = &checked.payload.json["result"];
    assert_eq!(
        checked_result["obligation_counts"],
        full_check.payload.json["result"]["obligation_counts"]
    );
    let finding = checked_result["findings"]
        .as_array()
        .ok_or("findings")?
        .iter()
        .find(|finding| finding["obligation"] == reference);
    if status == "satisfied" {
        assert!(finding.is_none());
        assert_eq!(checked.exit_code, 0, "{}", checked.payload.json);
        assert_eq!(checked_result["obligation_counts"]["satisfied"], 1);
        let unconfigured = check::execute_at(view("check")?, root, Some(at), None)?;
        assert_eq!(unconfigured.exit_code, 1);
        assert_eq!(
            unconfigured.payload.json["result"]["obligation_counts"]["unknown"],
            1
        );
    } else {
        let finding = finding.ok_or("checked obligation finding")?;
        assert_eq!(finding["status"], status, "{finding}");
        assert_eq!(
            finding["evidence"].as_str(),
            evidence.map(|(digest, _)| digest)
        );
    }
    let cell = matrix.payload.json["result"]["cells"]
        .as_array()
        .ok_or("matrix cells")?
        .iter()
        .find(|cell| {
            cell["obligations"]
                .as_array()
                .is_some_and(|references| references.iter().any(|value| value == reference))
        })
        .ok_or("matrix obligation")?;
    assert_eq!(cell["status"], status);
    let context_result = &context.payload.json["result"];
    let context_obligation = context_result["obligations"]
        .as_array()
        .ok_or("context obligations")?
        .iter()
        .find(|value| value["id"] == reference)
        .ok_or("context obligation")?;
    assert_eq!(context_obligation["status"], status);
    let observations = context_result["evidence"]["records"]
        .as_array()
        .ok_or("context evidence")?;
    let receipt = observations
        .iter()
        .find(|record| record["obligation"] == reference && record.get("digest").is_some());
    if let Some((digest, disposition)) = evidence {
        let receipt = receipt.ok_or("context evidence receipt")?;
        assert_eq!(receipt["digest"], digest);
        assert_eq!(receipt["disposition"], disposition);
    } else {
        assert!(receipt.is_none());
    }
    assert_eq!(snapshot_generated(root)?, before);
    Ok(json!({
        "denominator": report["denominator"],
        "filtered_count": hidden.payload.json["result"]["returned_count"],
        "pre_evidence": obligation["state"],
        "doctor": doctor.payload.json["result"]["status"],
        "check_exit": checked.exit_code,
        "check_counts": checked_result["obligation_counts"],
        "check_finding": finding.map(|value| value["status"].clone()),
        "matrix": cell["status"],
        "context": context_obligation["status"],
        "observation": receipt.map(|value| value["disposition"].clone()),
    }))
}

fn parsed<const N: usize>(args: [&str; N]) -> Result<ParsedCli, Box<dyn Error>> {
    let ParseOutcome::Run(parsed) = parse(args)? else {
        return Err("unexpected help".into());
    };
    Ok(parsed)
}

type GeneratedSnapshot = BTreeMap<PathBuf, Option<Vec<u8>>>;

fn snapshot_generated(root: &Path) -> Result<GeneratedSnapshot, Box<dyn Error>> {
    let generated = root.join(".eqm");
    let mut paths = BTreeMap::new();
    let mut directories = Vec::new();
    if generated.exists() {
        directories.push(generated);
    }
    while let Some(directory) = directories.pop() {
        paths.insert(directory.strip_prefix(root)?.to_path_buf(), None);
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                directories.push(entry.path());
            } else {
                paths.insert(
                    entry.path().strip_prefix(root)?.to_path_buf(),
                    Some(fs::read(entry.path())?),
                );
            }
        }
    }
    Ok(paths)
}
