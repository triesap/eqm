//! Actual process failures before and after workspace preparation.

#[path = "../src/test_support.rs"]
#[allow(dead_code)]
mod test_support;

use eqm_protocol::{COMMAND_FAILURE_SCHEMA_V2, CommandFailureCode, CommandFailureReportV2Dto};
use std::error::Error;
use std::path::Path;
use std::process::{Command, Output};

fn eqm(root: &Path, args: &[&str]) -> Result<Output, Box<dyn Error>> {
    Ok(Command::new(env!("CARGO_BIN_EXE_eqm"))
        .current_dir(root)
        .env_clear()
        .args(args)
        .output()?)
}

fn validate_failure(
    output: &Output,
    exit: i32,
    validator: &jsonschema::Validator,
) -> Result<CommandFailureReportV2Dto, Box<dyn Error>> {
    assert_eq!(output.status.code(), Some(exit), "{output:?}");
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    if !validator.is_valid(&value) {
        return Err(format!(
            "failure output schema errors {:?}",
            validator
                .iter_errors(&value)
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
        )
        .into());
    }
    let report = CommandFailureReportV2Dto::from_json(&output.stdout)?;
    assert_eq!(i32::from(report.error.exit_code), exit);
    Ok(report)
}

#[test]
fn every_cli_family_reports_usage_errors_after_json_selection() -> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let validator = test_support::schema_validator(COMMAND_FAILURE_SCHEMA_V2)?;
    for command in [
        &["init"][..],
        &["new"],
        &["fmt"],
        &["validate"],
        &["check"],
        &["show"],
        &["locate"],
        &["context"],
        &["matrix"],
        &["obligations"],
        &["diff"],
        &["affected"],
        &["discover"],
        &["reconcile"],
        &["verify"],
        &["attest"],
        &["release", "check"],
        &["explain"],
        &["doctor"],
        &["lock", "update"],
    ] {
        let args: Vec<_> = ["--format", "json", "--no-progress"]
            .into_iter()
            .chain(command.iter().copied())
            .chain(["--unknown-private-sentinel"])
            .collect();
        let output = eqm(workspace.path(), &args)?;
        let report = validate_failure(&output, 2, &validator)?;
        assert_eq!(report.error.code, CommandFailureCode::InvalidRequest);
        assert_eq!(serde_json::to_value(report.command)?, command.join("_"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("private-sentinel"));
        assert!(output.stderr.is_empty());
    }
    assert!(std::fs::read_dir(workspace.path())?.next().is_none());
    Ok(())
}

#[test]
fn execution_and_preflight_failures_preserve_the_admitted_output_contract()
-> Result<(), Box<dyn Error>> {
    let validator = test_support::schema_validator(COMMAND_FAILURE_SCHEMA_V2)?;
    let empty = tempfile::tempdir()?;
    let missing = eqm(
        empty.path(),
        &["--format", "json", "--no-progress", "check"],
    )?;
    assert_eq!(
        validate_failure(&missing, 6, &validator)?.error.code,
        CommandFailureCode::UnavailableWorkspace
    );
    let sarif = eqm(
        empty.path(),
        &["--format", "sarif", "--no-progress", "check"],
    )?;
    assert_eq!(sarif.status.code(), Some(6));
    let sarif: serde_json::Value = serde_json::from_slice(&sarif.stdout)?;
    assert_eq!(sarif["version"], "2.1.0");
    assert_eq!(
        sarif["runs"][0]["invocations"][0]["executionSuccessful"],
        false
    );
    serde_json::from_value::<eqm_protocol::SarifLogDto>(sarif)?;
    let markdown = eqm(
        empty.path(),
        &[
            "--format",
            "markdown",
            "--no-progress",
            "context",
            "account.signup",
        ],
    )?;
    assert_eq!(markdown.status.code(), Some(6));
    assert!(std::str::from_utf8(&markdown.stdout)?.starts_with("## Command failed"));
    assert!(std::fs::read_dir(empty.path())?.next().is_none());
    let unknown_diagnostic = eqm(
        empty.path(),
        &["--format", "json", "--no-progress", "explain", "EQM-E0999"],
    )?;
    assert_eq!(
        validate_failure(&unknown_diagnostic, 2, &validator)?
            .error
            .code,
        CommandFailureCode::InvalidRequest
    );

    let repository = test_support::example_repository()?;
    let root = repository.path();
    let refused = eqm(
        root,
        &[
            "--format",
            "json",
            "--no-progress",
            "verify",
            "--target",
            "android",
        ],
    )?;
    assert_eq!(
        validate_failure(&refused, 5, &validator)?.error.code,
        CommandFailureCode::InvalidAuthority
    );
    for args in [
        &["--format", "sarif", "verify"][..],
        &["--format", "sarif", "doctor"],
        &[
            "--format",
            "sarif",
            "release",
            "check",
            "--release-record",
            "record.json",
        ],
        &["--format", "markdown", "init"],
        &["--format", "json", "mcp", "serve"],
    ] {
        let output = eqm(root, args)?;
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
    }
    assert!(!root.join(".eqm").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn reserved_output_and_alias_refuse_before_workspace_mutation() -> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    let state = root.join(".eqm/results");
    std::fs::create_dir_all(&state)?;
    std::fs::write(state.join("prior.json"), b"owned evidence")?;
    std::os::unix::fs::symlink(&state, root.join("alias"))?;
    let validator = test_support::schema_validator(COMMAND_FAILURE_SCHEMA_V2)?;
    for path in [".eqm/results/prior.json", "alias/prior.json"] {
        let output = eqm(
            root,
            &[
                "--format",
                "json",
                "--no-progress",
                "--output",
                path,
                "init",
            ],
        )?;
        let report = validate_failure(&output, 6, &validator)?;
        assert_eq!(report.error.code, CommandFailureCode::OutputFailed);
        assert!(!root.join("eqm.toml").exists());
        assert_eq!(std::fs::read(state.join("prior.json"))?, b"owned evidence");
    }
    Ok(())
}
