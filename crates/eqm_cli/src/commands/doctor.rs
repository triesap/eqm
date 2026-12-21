//! Non-executing inspection of a consumer workspace.

use super::CommandExecution;
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{
    SessionError, SessionRequest, inspection_context, preparation_diagnostic, prepare,
};
use eqm_application::session::{DevelopmentStateInspection, inspect_development_state};
use eqm_manifest::LoadError;
use eqm_manifest::confined::{ConfinedReadError, read_confined};
use eqm_protocol::{
    CommandIdentity, DiagnosticDto, DoctorCheckDto, DoctorResultDto, ReportEnvelope,
    ResultStatusDto,
};
use std::collections::BTreeSet;
use std::error::Error;
use std::io::ErrorKind;
use std::path::Path;

const MAX_IGNORE_BYTES: usize = 1024 * 1024;

/// Inspects consumer prerequisites without running tools or creating state.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let evaluated_at = eqm_application::host_evaluation_second()?;
    let request = SessionRequest::at(parsed.global, parsed.command.name, evaluated_at);
    let mut checks = BTreeSet::new();
    let mut diagnostics = Vec::new();
    let digest = match prepare(&request, start) {
        Ok(workspace) => {
            checks.insert(ok(
                "config",
                "workspace configuration selected and strictly decoded",
            ));
            checks.insert(ok("pins", "workspace lock entries loaded and validated"));
            checks.insert(ok("workspace", "authored workspace graph finalized"));
            checks.insert(generated_state_check(workspace.repository_root()));
            Some(workspace.workspace_digest())
        }
        Err(error) => {
            let id = match error {
                SessionError::ConfigPath(_) | SessionError::Load(LoadError::Config(_)) => "config",
                SessionError::Load(LoadError::Lock(_)) => "pins",
                _ => "workspace",
            };
            let diagnostic = preparation_diagnostic(&error)?;
            checks.insert(failed(
                id,
                diagnostic.to_string(),
                "Correct the reported workspace input.",
            ));
            diagnostics.push(DiagnosticDto::from_domain(&diagnostic));
            None
        }
    };
    let status = if checks
        .iter()
        .any(|check| check.status == ResultStatusDto::Error)
    {
        ResultStatusDto::Error
    } else if checks
        .iter()
        .any(|check| check.status == ResultStatusDto::Partial)
    {
        ResultStatusDto::Partial
    } else {
        ResultStatusDto::Ok
    };
    let result = DoctorResultDto {
        kind: CommandIdentity::Doctor,
        checks,
        status,
    };
    let human = result
        .checks
        .iter()
        .map(|value| format!("{}: {:?}: {}", value.id, value.status, value.message))
        .collect::<Vec<_>>()
        .join("\n");
    let envelope = ReportEnvelope::new(
        CommandIdentity::Doctor,
        digest,
        inspection_context(offline, evaluated_at)?,
        Some(result),
        diagnostics,
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human,
            json: serde_json::from_slice(
                &envelope.to_public_json(eqm_protocol::MAX_REPORT_JSON_BYTES)?,
            )?,
            sarif: None,
            markdown: None,
        },
        exit_code: u8::from(status == ResultStatusDto::Error),
    })
}

fn ok(id: &str, message: &str) -> DoctorCheckDto {
    DoctorCheckDto {
        id: id.to_owned(),
        status: ResultStatusDto::Ok,
        message: message.to_owned(),
        remediation: None,
    }
}

fn failed(id: &str, message: String, remediation: &str) -> DoctorCheckDto {
    DoctorCheckDto {
        id: id.to_owned(),
        status: ResultStatusDto::Error,
        message,
        remediation: Some(remediation.to_owned()),
    }
}

fn generated_state_check(root: &Path) -> DoctorCheckDto {
    let ignore_declared = match generated_ignore_declared(root) {
        Ok(declared) => declared,
        Err(error) => {
            return failed(
                "generated_state",
                format!("generated-state ignore declaration could not be read ({error})"),
                "Inspect the repository .gitignore.",
            );
        }
    };
    if !ignore_declared {
        return failed(
            "generated_state",
            "workspace has no generated-state ignore declaration".into(),
            "Declare /.eqm/ in the repository .gitignore.",
        );
    }
    match inspect_development_state(root) {
        Ok(DevelopmentStateInspection::Complete) => ok(
            "generated_state",
            "generated state is absent or uses the supported layout",
        ),
        Ok(DevelopmentStateInspection::Incomplete(reason)) => DoctorCheckDto {
            id: "generated_state".into(),
            status: ResultStatusDto::Partial,
            message: format!("generated-state inspection is incomplete ({reason})"),
            remediation: Some(
                "Rerun when the store is available for complete read-only inspection.".into(),
            ),
        },
        Err(error) => failed(
            "generated_state",
            format!("generated-state inspection failed ({error})"),
            "Inspect the generated paths and store entries before running acquisition.",
        ),
    }
}

fn generated_ignore_declared(root: &Path) -> Result<bool, Box<dyn Error>> {
    let ignore = match read_confined(root, Path::new(".gitignore"), MAX_IGNORE_BYTES) {
        Ok(bytes) => String::from_utf8(bytes)?,
        Err(ConfinedReadError::Io(error)) if error.kind() == ErrorKind::NotFound => {
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    Ok(ignore
        .lines()
        .map(str::trim)
        .filter_map(|line| {
            let (exclude, pattern) = line
                .strip_prefix('!')
                .map_or((true, line), |pattern| (false, pattern));
            matches!(pattern, "/.eqm/" | ".eqm/" | "/.eqm" | ".eqm").then_some(exclude)
        })
        .next_back()
        .unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ParseOutcome, parse};
    use std::fs;

    fn run_doctor(root: &Path) -> Result<CommandExecution, Box<dyn Error>> {
        let ParseOutcome::Run(parsed) = parse(["doctor", "--format", "json", "--no-progress"])?
        else {
            return Err("unexpected help".into());
        };
        execute(parsed, root)
    }

    #[test]
    fn unmodified_consumer_is_healthy_without_contributor_toolchain() -> Result<(), Box<dyn Error>>
    {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        for contributor in ["Cargo.toml", "rust-toolchain.toml"] {
            assert!(!root.join(contributor).exists());
        }
        let execution = run_doctor(root)?;
        assert_eq!(execution.exit_code, 0, "{}", execution.payload.json);
        assert!(execution.payload.human.contains("workspace: Ok"));
        assert!(!root.join(".eqm").exists());
        Ok(())
    }

    #[test]
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    fn generated_store_is_inspected_without_changing_it() -> Result<(), Box<dyn Error>> {
        use eqm_application::storage::{
            StoreLocation, initialize_store_roots, sqlite::StoreEvidenceIndex,
        };

        let repository = crate::test_support::example_repository()?;
        let root = repository.path().canonicalize()?;
        let store = initialize_store_roots(StoreLocation::Development { repository: &root })?;
        drop(StoreEvidenceIndex::open(&store)?);
        let path = root.join(".eqm/store/index/evidence.sqlite3");
        let original = fs::read(&path)?;
        let index = path.parent().ok_or("index directory")?;
        let names = |directory: &Path| {
            fs::read_dir(directory)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<Result<BTreeSet<_>, _>>()
        };
        let before = names(index)?;
        let healthy = run_doctor(&root)?;
        assert_eq!(healthy.exit_code, 0, "{}", healthy.payload.json);
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(names(index)?, before);
        let extra = index.join("unexpected");
        fs::write(&extra, "untouched")?;
        let invalid = run_doctor(&root)?;
        assert_eq!(invalid.exit_code, 1);
        assert!(
            invalid
                .payload
                .human
                .contains("unrecognized evidence store index entry")
        );
        assert_eq!(fs::read_to_string(&extra)?, "untouched");
        std::fs::remove_file(extra)?;
        let wal = index.join("evidence.sqlite3-wal");
        let shm = index.join("evidence.sqlite3-shm");
        if shm.exists() {
            fs::remove_file(&shm)?;
        }
        fs::write(&wal, "retained-wal")?;
        let incomplete = run_doctor(&root)?;
        assert_eq!(incomplete.payload.json["result"]["status"], "partial");
        assert!(incomplete.payload.human.contains("existing shared memory"));
        assert_eq!(fs::read_to_string(wal)?, "retained-wal");
        assert!(!shm.exists());
        assert_eq!(fs::read(path)?, original);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn generated_alias_is_rejected_without_inspecting_its_destination() -> Result<(), Box<dyn Error>>
    {
        let repository = crate::test_support::example_repository()?;
        let destination = tempfile::tempdir()?;
        std::os::unix::fs::symlink(destination.path(), repository.path().join(".eqm"))?;
        let invalid = run_doctor(repository.path())?;
        assert_eq!(invalid.exit_code, 1);
        assert!(invalid.payload.human.contains("generated_state: Error"));
        assert!(fs::read_dir(destination.path())?.next().is_none());
        Ok(())
    }
}
