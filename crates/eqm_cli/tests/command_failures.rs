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
        &["--format", "sarif", "show", "capability", "account.create"],
        &[
            "--format",
            "markdown",
            "locate",
            "account.create.signup.identifier",
        ],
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

#[test]
fn inspection_renders_accepted_formats_and_retains_the_preparation_source()
-> Result<(), Box<dyn Error>> {
    let repository = test_support::example_repository()?;
    let root = repository.path();
    for command in [
        &["doctor"][..],
        &["show", "capability", "account.create"],
        &["locate", "account.create.signup.identifier"],
        &["validate"],
    ] {
        for format in ["human", "json"] {
            let args = ["--no-progress", "--format", format]
                .into_iter()
                .chain(command.iter().copied())
                .collect::<Vec<_>>();
            let result = eqm(root, &args)?;
            assert_eq!(result.status.code(), Some(0), "{result:?}");
            if format == "json" {
                let json: serde_json::Value = serde_json::from_slice(&result.stdout)?;
                assert_eq!(json["command"], command[0]);
            } else {
                assert!(!result.stdout.is_empty());
            }
        }
    }
    let config_path = root.join("eqm.toml");
    let config = std::fs::read_to_string(&config_path)?;
    std::fs::write(&config_path, format!("{config}\ninvalid = [)\n"))?;
    let mut diagnostic_line = None;
    for (command, exit) in [("doctor", 1), ("validate", 3)] {
        let output = eqm(root, &["--no-progress", "--format", "json", command])?;
        assert_eq!(output.status.code(), Some(exit), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let source = &report["diagnostics"][0]["source"];
        assert_eq!(source["uri"], "file:eqm.toml");
        let line = source["start"]["line"].as_u64().ok_or("diagnostic line")?;
        assert!(line > 1);
        assert_eq!(*diagnostic_line.get_or_insert(line), line);
    }
    let sarif = eqm(root, &["--no-progress", "--format", "sarif", "validate"])?;
    assert_eq!(sarif.status.code(), Some(3));
    let report: serde_json::Value = serde_json::from_slice(&sarif.stdout)?;
    let location = &report["runs"][0]["results"][0]["locations"][0]["physicalLocation"];
    assert_eq!(location["artifactLocation"]["uri"], "eqm.toml");
    assert_eq!(location["region"]["startLine"].as_u64(), diagnostic_line);
    std::fs::write(config_path, config)?;

    let source = "eqm/contracts/account.create.toml";
    let path = root.join(source);
    let original = std::fs::read_to_string(&path)?;
    let invalid = original.replace("owner://team/identity_product", "unqualified-owner");
    assert_ne!(invalid, original);
    std::fs::write(&path, invalid)?;
    for (command, exit) in [("doctor", 1), ("validate", 3)] {
        let output = eqm(root, &["--no-progress", "--format", "json", command])?;
        assert_eq!(output.status.code(), Some(exit), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let diagnostic = &report["diagnostics"][0];
        assert!(
            diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.contains("contract conversion failed")
                    && message.contains(source)),
            "{diagnostic}"
        );
        assert!(diagnostic.get("source").is_none());
    }
    let validator = test_support::schema_validator(COMMAND_FAILURE_SCHEMA_V2)?;
    for command in [
        &["show", "capability", "account.create"][..],
        &["locate", "account.create.signup.identifier"],
    ] {
        let args = ["--no-progress", "--format", "json"]
            .into_iter()
            .chain(command.iter().copied())
            .collect::<Vec<_>>();
        let failure = validate_failure(&eqm(root, &args)?, 6, &validator)?;
        assert_eq!(failure.error.code, CommandFailureCode::InvalidAuthority);
        assert_eq!(failure.error.source.as_deref(), Some(source));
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
