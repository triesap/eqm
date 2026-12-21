//! Conservative affected analysis from exact Git or explicit paths.

use super::{CommandExecution, diff, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{SessionRequest, prepare};
use eqm_application::query::project_affected;
use eqm_protocol::{CommandIdentity, EvaluationModeDto, InvocationContextDto, ReportEnvelope};
use std::collections::BTreeSet;
use std::error::Error;
use std::path::Path;

/// Computes an exact or conservative affected set without executing product code.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let legacy_mcp_report = parsed.global.legacy_mcp_report;
    let profiles = parsed.global.profiles.clone();
    let scenarios = parsed.global.scenarios.clone();
    let policy = parsed.global.policy.clone();
    let baseline_identity = parsed.global.baseline.clone().ok_or("baseline required")?;
    let explicit = option_values(&parsed, "--path");
    let request = SessionRequest::new(parsed.global, parsed.command.name);
    let current = prepare(&request, start)?;
    let baseline = diff::prepare_identity(
        &baseline_identity,
        &current,
        request.global.config.as_deref(),
    )?;
    let paths = if explicit.is_empty() {
        if !diff::is_full_object_id(&baseline_identity) {
            return Err("Git-derived affected analysis requires a full commit object ID".into());
        }
        git_changed_paths(current.repository_root(), &baseline_identity)?
    } else {
        explicit
    };
    let (scope, identities) =
        evaluation::prepare_scope(&current, policy.as_deref(), &profiles, &scenarios)?;
    let result = project_affected(&current, &baseline, &scope, &identities, paths)?;
    let unit_count = result.units.len();
    let envelope = ReportEnvelope::new(
        CommandIdentity::Affected,
        Some(current.workspace_digest()),
        context(offline)?,
        Some(result),
        evaluation::scope_diagnostics(scope.derivation())?
            .iter()
            .map(eqm_protocol::DiagnosticDto::from_domain)
            .collect(),
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human: format!("{unit_count} affected units"),
            json: serde_json::from_slice(&crate::renderer::result_bytes(
                &envelope,
                legacy_mcp_report,
                eqm_protocol::MAX_REPORT_JSON_BYTES,
            )?)?,
            sarif: None,
            markdown: None,
        },
        exit_code: 0,
    })
}

pub(super) fn git_changed_paths(
    repository: &Path,
    baseline: &str,
) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let git = Path::new("/usr/bin/git").canonicalize()?;
    let baseline = baseline.parse()?;
    Ok(eqm_application::source::read_development_affected_paths(
        repository, &git, &baseline,
    )?)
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

fn context(offline: bool) -> Result<InvocationContextDto<(), ()>, Box<dyn Error>> {
    let instant = eqm_application::host_evaluation_second()?;
    Ok(InvocationContextDto::new(
        EvaluationModeDto::Development,
        Vec::new(),
        None,
        None,
        offline,
        instant,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    fn git_acquisition_includes_dirty_and_untracked_paths() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let run = |arguments: &[&str]| -> Result<(), Box<dyn Error>> {
            let status = Command::new("git")
                .args(arguments)
                .current_dir(directory.path())
                .status()?;
            if status.success() {
                Ok(())
            } else {
                Err("git fixture".into())
            }
        };
        run(&["init", "-q"])?;
        fs::write(directory.path().join("tracked.txt"), "before\n")?;
        run(&["add", "tracked.txt"])?;
        run(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ])?;
        let baseline = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(directory.path())
                .output()?
                .stdout,
        )?
        .trim()
        .to_owned();
        fs::write(directory.path().join("tracked.txt"), "after\n")?;
        fs::write(directory.path().join("untracked.txt"), "new\n")?;
        assert_eq!(
            git_changed_paths(directory.path(), &baseline)?,
            BTreeSet::from(["tracked.txt".to_owned(), "untracked.txt".to_owned()])
        );
        fs::write(directory.path().join("later change.txt"), "later\n")?;
        assert!(git_changed_paths(directory.path(), &baseline)?.contains("later change.txt"));
        Ok(())
    }
}
