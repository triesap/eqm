//! Exact baseline-to-candidate semantic graph comparison.

use super::CommandExecution;
use crate::cli::{CommandName, GlobalOptions, ParsedCli};
use crate::renderer::OutputPayload;
use crate::session::{PreparedSession, SessionRequest, prepare};
use eqm_application::query::semantic_projection;
use eqm_engine::{SemanticChangeKind, SemanticValue, classify_diffs};
use eqm_protocol::{
    CommandIdentity, DiffResultDto, EvaluationModeDto, InvocationContextDto, ReportEnvelope,
    SemanticChangeDto,
};
use serde_json::Value;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Compares exact prepared semantic graphs without evaluating or executing product code.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let baseline_identity = parsed.global.baseline.clone().ok_or("baseline required")?;
    let candidate_identity = option_value(&parsed, "--candidate").map(ToOwned::to_owned);
    let request = SessionRequest::new(parsed.global, parsed.command.name);
    let current = prepare(&request, start)?;
    let config = request.global.config.as_deref();
    let baseline = prepare_identity(&baseline_identity, &current, config)?;
    let candidate = candidate_identity
        .as_deref()
        .map(|identity| prepare_identity(identity, &current, config))
        .transpose()?
        .unwrap_or_else(|| current.clone());
    let changes = classify_diffs(
        &semantic_projection(&baseline),
        &semantic_projection(&candidate),
    )
    .into_iter()
    .map(|change| {
        Ok(SemanticChangeDto {
            unit: change.coordinate.unit.map(|value| value.to_string()),
            requirement: change.coordinate.requirement.map(|value| value.to_string()),
            target: change.coordinate.target.map(|value| value.to_string()),
            facet: change.coordinate.facet.map(|value| value.to_string()),
            kind: change_kind(change.kind).to_owned(),
            field: change.coordinate.field.to_string(),
            before: change.before.map(semantic_value).transpose()?,
            after: change.after.map(semantic_value).transpose()?,
        })
    })
    .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    let count = changes.len();
    let result = DiffResultDto {
        kind: CommandIdentity::Diff,
        baseline_digest: baseline.workspace_digest().to_string(),
        candidate_digest: candidate.workspace_digest().to_string(),
        changes,
    };
    let envelope = ReportEnvelope::new(
        CommandIdentity::Diff,
        Some(candidate.workspace_digest()),
        context(offline)?,
        Some(result),
        Vec::new(),
    )?;
    Ok(CommandExecution {
        payload: OutputPayload {
            human: format!("{count} semantic changes"),
            json: serde_json::from_slice(
                &envelope.to_public_json(eqm_protocol::MAX_REPORT_JSON_BYTES)?,
            )?,
            sarif: None,
            markdown: None,
        },
        exit_code: 0,
    })
}

pub(super) fn prepare_identity(
    identity: &str,
    current: &PreparedSession,
    config: Option<&Path>,
) -> Result<PreparedSession, Box<dyn Error>> {
    if identity.starts_with("sha256:") {
        return if identity == current.workspace_digest().to_string() {
            Ok(current.clone())
        } else {
            Err("semantic digest is exact but its prepared bytes are unavailable".into())
        };
    }
    let path = PathBuf::from(identity);
    if path.exists() {
        let start = if path.is_file() {
            path.parent().ok_or("baseline path parent")?
        } else {
            path.as_path()
        };
        return Ok(prepare(&baseline_request(current, None), start)?);
    }
    if !is_full_object_id(identity) {
        return Err(
            "baseline identity must be an exact digest, path, or full commit object ID".into(),
        );
    }
    prepare_commit(identity, current, config)
}

pub(super) fn prepare_commit(
    identity: &str,
    current: &PreparedSession,
    config: Option<&Path>,
) -> Result<PreparedSession, Box<dyn Error>> {
    prepare_local_commit(identity, current, config, false)
}

pub(super) fn prepare_affected_commit(
    identity: &str,
    current: &PreparedSession,
    config: Option<&Path>,
) -> Result<PreparedSession, Box<dyn Error>> {
    prepare_local_commit(identity, current, config, true)
}

fn prepare_local_commit(
    identity: &str,
    current: &PreparedSession,
    config: Option<&Path>,
    allow_local_names: bool,
) -> Result<PreparedSession, Box<dyn Error>> {
    if !is_full_object_id(identity) {
        return Err("baseline commit requires a full object ID".into());
    }
    let temporary = tempfile::tempdir()?;
    let repository = current.repository_root();
    let archive = temporary.path().join("repository.tar");
    let checkout = temporary.path().join("checkout");
    fs::create_dir(&checkout)?;
    let git = Path::new("/usr/bin/git").canonicalize()?;
    let commit = identity.parse()?;
    let write_archive = if allow_local_names {
        eqm_application::source::write_development_affected_commit_archive
    } else {
        eqm_application::source::write_development_commit_archive
    };
    let tree = write_archive(repository, &git, &commit, &archive)?;
    let extracted = Command::new("/usr/bin/tar")
        .args(["-xf"])
        .arg(&archive)
        .args(["-C"])
        .arg(&checkout)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !extracted.success() {
        return Err("commit archive extraction failed".into());
    }
    tree.verify_staging(repository, &git, &checkout)?;
    fs::create_dir(checkout.join(".git"))?;
    Ok(prepare(&baseline_request(current, config), &checkout)?)
}

fn baseline_request(current: &PreparedSession, config: Option<&Path>) -> SessionRequest {
    SessionRequest::at(
        GlobalOptions {
            config: config.map(Path::to_path_buf),
            ..GlobalOptions::default()
        },
        CommandName::Diff,
        current.evaluation_time(),
    )
}

pub(super) fn is_full_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn semantic_value(value: SemanticValue) -> Result<Value, Box<dyn Error>> {
    Ok(match value {
        SemanticValue::Opaque(value) => serde_json::from_str(&value)?,
        SemanticValue::Strength(value) => Value::from(value),
    })
}

const fn change_kind(value: SemanticChangeKind) -> &'static str {
    match value {
        SemanticChangeKind::Strengthened => "strengthened",
        SemanticChangeKind::Weakened => "weakened",
        SemanticChangeKind::Added => "added",
        SemanticChangeKind::Removed => "removed",
        SemanticChangeKind::Evidence => "evidence",
        SemanticChangeKind::Waiver => "waiver",
        SemanticChangeKind::Exposure => "exposure",
        SemanticChangeKind::Nonnormative => "nonnormative",
    }
}

fn option_value<'a>(parsed: &'a ParsedCli, name: &str) -> Option<&'a str> {
    parsed.command.options.get(name)?.first()?.as_deref()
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

    #[test]
    fn explicit_checkout_discovers_its_own_configuration() -> Result<(), Box<dyn Error>> {
        let current = crate::test_support::example_repository()?;
        let baseline = crate::test_support::example_repository()?;
        let alternate = Path::new("alternate.toml");
        let config = fs::read_to_string(current.path().join("eqm.toml"))?;
        fs::write(
            current.path().join(alternate),
            config.replace("framework = \"swiftui\"", "framework = \"sveltekit\""),
        )?;
        let request = SessionRequest::new(
            GlobalOptions {
                config: Some(alternate.to_owned()),
                ..GlobalOptions::default()
            },
            CommandName::Diff,
        );
        let current = prepare(&request, current.path())?;
        let baseline_identity = baseline.path().to_str().ok_or("fixture baseline path")?;
        let selected = prepare_identity(baseline_identity, &current, Some(alternate))?;
        let expected = prepare(&baseline_request(&current, None), baseline.path())?;
        assert_eq!(selected.workspace_digest(), expected.workspace_digest());
        assert_ne!(selected.workspace_digest(), current.workspace_digest());
        Ok(())
    }
    use crate::cli::{ParseOutcome, parse};

    #[test]
    fn exact_path_and_digest_baselines_are_unchanged_and_floating_is_rejected()
    -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let root = repository.path();
        let identity = root.to_string_lossy().to_string();
        let ParseOutcome::Run(parsed) = parse([
            "diff",
            "--baseline",
            &identity,
            "--format",
            "json",
            "--no-progress",
        ])?
        else {
            return Err("unexpected help".into());
        };
        let result = execute(parsed, root)?;
        assert_eq!(result.exit_code, 0);
        assert!(
            result.payload.json["result"]["changes"]
                .as_array()
                .ok_or("changes")?
                .is_empty()
        );
        let current = prepare(
            &SessionRequest::new(GlobalOptions::default(), CommandName::Diff),
            root,
        )?;
        assert_eq!(
            prepare_identity(&current.workspace_digest().to_string(), &current, None)?
                .workspace_digest(),
            current.workspace_digest()
        );
        assert!(prepare_identity("master", &current, None).is_err());
        Ok(())
    }
}
