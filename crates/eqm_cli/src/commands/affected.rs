//! Conservative affected analysis from exact Git or explicit paths.

use super::{CommandExecution, diff, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{SessionRequest, prepare};
use eqm_application::query::analyze_prepared_impact;
use eqm_application::source::DevelopmentPathChanges;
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
    let config = request.global.config.as_deref();
    let git_baseline = diff::is_full_object_id(&baseline_identity);
    if explicit.is_empty() && !git_baseline {
        return Err("Git-derived affected analysis requires a full commit object ID".into());
    }
    let baseline = if git_baseline {
        diff::prepare_affected_commit(&baseline_identity, &current, config)?
    } else {
        diff::prepare_identity(&baseline_identity, &current, config)?
    };
    let changes = if explicit.is_empty() {
        git_changes(current.repository_root(), &baseline_identity)?
    } else {
        explicit.into()
    };
    let (scope, identities) =
        evaluation::prepare_scope(&current, policy.as_deref(), &profiles, &scenarios)?;
    let impact = analyze_prepared_impact(&current, &baseline, &scope, &identities, changes)?;
    let fallback = impact.diagnostics()?;
    let mut human = format!("{} affected units", impact.result.units.len());
    for diagnostic in &fallback {
        human.push('\n');
        human.push_str(diagnostic.message());
    }
    let mut diagnostics = evaluation::scope_diagnostics(scope.derivation())?;
    diagnostics.extend(fallback);
    let envelope = ReportEnvelope::new(
        CommandIdentity::Affected,
        Some(current.workspace_digest()),
        context(offline)?,
        Some(impact.result),
        diagnostics
            .iter()
            .map(eqm_protocol::DiagnosticDto::from_domain)
            .collect(),
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human,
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

pub(super) fn git_changes(
    repository: &Path,
    baseline: &str,
) -> Result<DevelopmentPathChanges, Box<dyn Error>> {
    let git = Path::new("/usr/bin/git").canonicalize()?;
    let baseline = baseline.parse()?;
    Ok(eqm_application::source::read_development_affected_changes(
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
            git_changes(directory.path(), &baseline)?.paths(),
            &BTreeSet::from(["tracked.txt".to_owned(), "untracked.txt".to_owned()])
        );
        fs::write(directory.path().join("later change.txt"), "later\n")?;
        assert!(
            git_changes(directory.path(), &baseline)?
                .paths()
                .contains("later change.txt")
        );
        Ok(())
    }
}
