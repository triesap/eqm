//! In-toto statements from archived decisions and legacy evidence.

use super::{CommandExecution, evaluation};
use crate::cli::ParsedCli;
use crate::renderer::OutputPayload;
use crate::session::{PreparedSession, SessionRequest, prepare};
use eqm_application::evaluation::local_acquisition_profiles;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
use eqm_application::trust::decision_signing::{AttestationSigningAuthority, sign_stored_decision};
use eqm_domain::{RepoPath, Sha256Digest, ToolVersion, UtcInstant};
use eqm_protocol::{
    AttestResultDto, AttestationPredicateDto, AttestationSubjectDto, CommandIdentity,
    EvaluationModeDto, EvidenceResultDto, EvidenceSubjectDto, InTotoStatementDto,
    InvocationContextDto, ReportEnvelope, SubjectDigestDto,
};
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Emits one unsigned statement without acquiring or reevaluating evidence.
pub fn execute(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    if option(&parsed, "--signer").is_some() {
        return Err("no signer authority is configured for this workspace".into());
    }
    execute_unsigned(parsed, start)
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
pub(super) fn execute_with_signer(
    parsed: ParsedCli,
    start: &Path,
    cancellation: &eqm_runner::CancellationToken,
    authority: Option<&AttestationSigningAuthority<'_>>,
) -> Result<CommandExecution, Box<dyn Error>> {
    let Some(authority) = authority else {
        return execute(parsed, start);
    };
    let Some(signer) = option(&parsed, "--signer") else {
        return execute_unsigned(parsed, start);
    };
    let decision = selected_decision(&parsed)?
        .ok_or_else(|| crate::cli::usage("--signer requires --decision"))?;
    let signer = eqm_domain::SelectorText::new(signer)
        .map_err(|_| crate::cli::usage("--signer requires a valid signer identity"))?;
    if !authority.authorizes(&signer, decision) {
        return Err(eqm_application::AuthorityError::Invalid.into());
    }
    let offline = parsed.global.offline;
    let request = SessionRequest::new(parsed.global, parsed.command.name);
    let session = prepare(&request, start)?;
    let statement = sign_stored_decision(
        &session,
        decision,
        &signer,
        offline,
        cancellation,
        authority,
    )?;
    render_archive(&session, offline, statement, Some(signer.to_string()))
}

fn execute_unsigned(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    if let Some(decision) = selected_decision(&parsed)? {
        return execute_archived(parsed, start, decision);
    }
    execute_legacy(parsed, start)
}

fn selected_decision(parsed: &ParsedCli) -> Result<Option<Sha256Digest>, ArchiveSelectionError> {
    if let Some(decision) = option(parsed, "--decision") {
        if parsed.command.options.contains_key("--evidence") {
            return Err(ArchiveSelectionError::Evidence);
        }
        if parsed.global.policy.is_some()
            || !parsed.global.profiles.is_empty()
            || !parsed.global.scenarios.is_empty()
            || parsed.global.baseline.is_some()
        {
            return Err(ArchiveSelectionError::Scope);
        }
        return decision
            .parse()
            .map(Some)
            .map_err(|_| ArchiveSelectionError::Digest);
    }
    Ok(None)
}

#[derive(Debug)]
pub(crate) enum ArchiveSelectionError {
    Evidence,
    Scope,
    Digest,
}

impl fmt::Display for ArchiveSelectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Evidence => "--decision cannot be combined with --evidence. The archive defines the evidence set.",
            Self::Scope => "--decision cannot be combined with --policy, --profile, --scenario, or --baseline. The archive defines the scope.",
            Self::Digest => "--decision requires a canonical sha256: digest.",
        })
    }
}

impl Error for ArchiveSelectionError {}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn execute_archived(
    parsed: ParsedCli,
    start: &Path,
    decision: Sha256Digest,
) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let request = SessionRequest::new(parsed.global, parsed.command.name);
    let session = prepare(&request, start)?;
    let statement = eqm_application::attestation::attest_stored_decision(&session, decision)?;
    render_archive(&session, offline, statement, None)
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn render_archive<S: serde::Serialize>(
    session: &PreparedSession,
    offline: bool,
    statement: S,
    signer: Option<String>,
) -> Result<CommandExecution, Box<dyn Error>> {
    // The envelope describes this local read. The statement records the archived instant.
    let context = crate::session::inspection_context(offline, session.evaluation_time())?;
    let signed = signer.is_some();
    render(
        ReportEnvelope::new(
            CommandIdentity::Attest,
            Some(session.workspace_digest()),
            context,
            Some(AttestResultDto {
                kind: CommandIdentity::Attest,
                statement,
                signed,
                signer,
            }),
            Vec::new(),
        )?,
        signed,
    )
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
)))]
fn execute_archived(
    _: ParsedCli,
    _: &Path,
    _: Sha256Digest,
) -> Result<CommandExecution, Box<dyn Error>> {
    Err(eqm_application::storage::StoreRootError::UnsupportedHost.into())
}

fn execute_legacy(parsed: ParsedCli, start: &Path) -> Result<CommandExecution, Box<dyn Error>> {
    let offline = parsed.global.offline;
    let profiles = parsed.global.profiles.clone();
    let scenarios = parsed.global.scenarios.clone();
    let policy = parsed.global.policy.clone();
    let requested = option_values(&parsed, "--evidence");
    let request = SessionRequest::new(parsed.global, parsed.command.name);
    let session = prepare(&request, start)?;
    let (scope, _) = evaluation::prepare_scope(&session, policy.as_deref(), &profiles, &scenarios)?;
    let paths = evidence_paths(&session, &requested)?;
    if paths.is_empty() {
        return Err("attestation requires at least one validated evidence result".into());
    }
    let evidence = read_evidence_set(&session, &paths)?;
    let evaluation_subject = common_subject(&evidence)?;
    validate_subject_binding(&session, &evaluation_subject)?;
    let evidence_digests = evidence
        .iter()
        .map(|value| value.result_digest.clone())
        .collect::<BTreeSet<_>>();
    let policy_digest = common_required(
        evidence.iter().map(|value| value.policy_digest.as_str()),
        "policy digest",
    )?;
    if policy_digest != session.workspace_digest().to_string() {
        return Err("evidence policy digest does not bind the prepared workspace".into());
    }
    let runtime_facts_digest = common_optional(
        evidence
            .iter()
            .map(|value| value.runtime_facts_digest.as_deref()),
        "runtime facts digest",
    )?;
    let release_record_digest = common_optional(
        evidence
            .iter()
            .map(|value| value.release_record_digest.as_deref()),
        "release record digest",
    )?;
    let profile_values = local_acquisition_profiles(scope.selection())?;
    if evidence
        .iter()
        .any(|value| value.profile_values != profile_values)
    {
        return Err("evidence profile values do not bind the prepared selection".into());
    }
    let release_status = if release_record_digest.is_some() {
        "unknown"
    } else {
        "not_applicable"
    };
    let subject_coordinates = evidence
        .iter()
        .map(|value| {
            let digest = value
                .subject
                .target_configuration_digest
                .strip_prefix("sha256:")
                .ok_or("target configuration digest")?;
            Ok((format!("target:{}", value.target), digest.to_owned()))
        })
        .collect::<Result<BTreeSet<_>, Box<dyn Error>>>()?;
    let subjects = subject_coordinates
        .into_iter()
        .map(|(name, sha256)| AttestationSubjectDto {
            name,
            digest: SubjectDigestDto { sha256 },
        })
        .collect();
    let statement = InTotoStatementDto::new(
        subjects,
        AttestationPredicateDto {
            tool_version: ToolVersion::CURRENT.as_str().to_owned(),
            command: "attest".to_owned(),
            workspace_digest: session.workspace_digest().to_string(),
            policy_digest,
            profile_values,
            evaluation_subject,
            evidence_digests,
            runtime_facts_digest,
            release_record_digest,
            trust_config_digest: trust_config_digest(&session).to_string(),
            evaluated_at: evaluated_at()?.to_string(),
            // The unsigned path has no verifier that can establish either verdict.
            conformance: "unknown".to_owned(),
            equivalence: "unknown".to_owned(),
            release_status: release_status.to_owned(),
            waivers: BTreeSet::new(),
        },
    )?;
    let result = AttestResultDto {
        kind: CommandIdentity::Attest,
        statement,
        signed: false,
        signer: None,
    };
    render(
        ReportEnvelope::new(
            CommandIdentity::Attest,
            Some(session.workspace_digest()),
            context(offline)?,
            Some(result),
            evaluation::scope_diagnostics(scope.derivation())?
                .iter()
                .map(eqm_protocol::DiagnosticDto::from_domain)
                .collect(),
        )?,
        false,
    )
}

fn render<S: serde::Serialize>(
    envelope: ReportEnvelope<AttestResultDto<S>, (), ()>,
    signed: bool,
) -> Result<CommandExecution, Box<dyn Error>> {
    let json: serde_json::Value =
        serde_json::from_slice(&envelope.to_public_json(eqm_protocol::MAX_REPORT_JSON_BYTES)?)?;
    let human = if signed {
        let statement = json
            .pointer("/result/statement")
            .ok_or("missing signed attestation statement")?;
        serde_json::to_string(statement)?
    } else {
        "unsigned attestation emitted".to_owned()
    };
    Ok(CommandExecution {
        payload: OutputPayload {
            human,
            json,
            sarif: None,
            markdown: None,
        },
        exit_code: 0,
    })
}

pub(super) fn evidence_paths(
    session: &PreparedSession,
    requested: &BTreeSet<String>,
) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut paths = if requested.is_empty() {
        optional_input_paths(session, Path::new(".eqm/results"))?
    } else {
        if requested.len() > eqm_manifest::confined::MAX_INGRESS_ENTRIES {
            return Err("evidence selection exceeds the entry limit".into());
        }
        requested
            .iter()
            .map(|value| {
                if let Some(hex) = value.strip_prefix("sha256:") {
                    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        return Err("invalid evidence digest".into());
                    }
                    Ok(session
                        .repository_root()
                        .join(".eqm/results")
                        .join(format!("{hex}.json")))
                } else {
                    let path = RepoPath::new(value)?;
                    Ok(session.repository_root().join(path.as_str()))
                }
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?
    };
    paths.sort();
    paths.dedup();
    Ok(paths)
}

pub(super) fn optional_input_paths(
    session: &PreparedSession,
    relative: &Path,
) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    use eqm_manifest::confined::{ConfinedReadError, MAX_INGRESS_ENTRIES, list_confined};

    let root = session.repository_root();
    let mut names = match list_confined(root, relative, MAX_INGRESS_ENTRIES) {
        Ok(names) => names,
        Err(ConfinedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error.into()),
    };
    names.sort_unstable();
    let directory = root.join(relative);
    Ok(names.into_iter().map(|name| directory.join(name)).collect())
}

pub(super) fn read_evidence_set(
    session: &PreparedSession,
    paths: &[PathBuf],
) -> Result<Vec<EvidenceResultDto>, Box<dyn Error>> {
    Ok(read_evidence_originals(session, paths)?
        .into_iter()
        .map(|(record, _)| record)
        .collect())
}

pub(super) type EvidenceOriginal = (EvidenceResultDto, Vec<u8>);

pub(super) fn read_evidence_originals(
    session: &PreparedSession,
    paths: &[PathBuf],
) -> Result<Vec<EvidenceOriginal>, Box<dyn Error>> {
    let mut remaining = eqm_manifest::confined::MAX_INGRESS_BATCH_BYTES;
    paths
        .iter()
        .map(|path| read_evidence(session, path, &mut remaining))
        .collect()
}

fn read_evidence(
    session: &PreparedSession,
    path: &Path,
    remaining: &mut usize,
) -> Result<EvidenceOriginal, Box<dyn Error>> {
    use eqm_manifest::confined::{ConfinedFile, ConfinedReadError};

    let root = session.repository_root();
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "evidence escaped repository confinement")?;
    let bounded_error = |error| -> Box<dyn Error> {
        match error {
            ConfinedReadError::Symlink
            | ConfinedReadError::WrongType
            | ConfinedReadError::TooLarge => "evidence must be a bounded regular file".into(),
            _ => error.into(),
        }
    };
    let file = ConfinedFile::open(root, relative).map_err(bounded_error)?;
    if file.byte_len() > *remaining as u64 {
        return Err("evidence batch exceeds the aggregate byte limit".into());
    }
    let bytes = file
        .read(eqm_domain::MAX_RAW_EVIDENCE_BYTES, remaining)
        .map_err(bounded_error)?;
    Ok((EvidenceResultDto::decode(&bytes)?, bytes))
}

fn common_subject(evidence: &[EvidenceResultDto]) -> Result<EvidenceSubjectDto, Box<dyn Error>> {
    let first = evidence.first().ok_or("evidence required")?.subject.clone();
    if evidence.iter().any(|value| value.subject != first) {
        return Err("evidence subjects do not match exactly".into());
    }
    Ok(first)
}

fn validate_subject_binding(
    session: &PreparedSession,
    subject: &EvidenceSubjectDto,
) -> Result<(), Box<dyn Error>> {
    let repository: eqm_domain::RepositoryIdentity = subject.repository.parse()?;
    let current_repository = repository_identity(session.repository_root())?;
    let current_commit = git_output(session.repository_root(), &["rev-parse", "HEAD"])?;
    if Sha256Digest::hash_content(repository.as_str().as_bytes()).to_string()
        != subject.repository_id_digest
        || subject.target_configuration_digest != session.workspace_digest().to_string()
        || repository.as_str() != current_repository
        || subject.source_commit != current_commit
    {
        return Err("evidence subject does not bind the prepared workspace".into());
    }
    let _: eqm_domain::SourceCommit = subject.source_commit.parse()?;
    let _: Sha256Digest = subject.target_configuration_digest.parse()?;
    Ok(())
}

pub(super) fn repository_identity(root: &Path) -> Result<String, Box<dyn Error>> {
    Ok(eqm_application::source::repository_identity(root)?
        .as_str()
        .to_owned())
}

pub(super) fn git_output(root: &Path, arguments: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(root)
        .output()?;
    if !output.status.success() {
        return Err("Git identity acquisition failed".into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn common_required<'a>(
    mut values: impl Iterator<Item = &'a str>,
    name: &str,
) -> Result<String, Box<dyn Error>> {
    let first = values.next().ok_or("evidence required")?.to_owned();
    if values.any(|value| value != first) {
        return Err(format!("evidence {name} values differ").into());
    }
    Ok(first)
}

fn common_optional<'a>(
    mut values: impl Iterator<Item = Option<&'a str>>,
    name: &str,
) -> Result<Option<String>, Box<dyn Error>> {
    let first = values.next().ok_or("evidence required")?.map(str::to_owned);
    if values.any(|value| value != first.as_deref()) {
        return Err(format!("evidence {name} values differ").into());
    }
    Ok(first)
}

pub(super) fn trust_config_digest(session: &PreparedSession) -> Sha256Digest {
    Sha256Digest::hash_content(
        format!("eqm:v1:trust-config\0{}", session.workspace_digest()).as_bytes(),
    )
}

fn option<'a>(parsed: &'a ParsedCli, name: &str) -> Option<&'a str> {
    parsed
        .command
        .options
        .get(name)
        .and_then(|values| values.first())
        .and_then(Option::as_deref)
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

fn evaluated_at() -> Result<UtcInstant, Box<dyn Error>> {
    Ok(eqm_application::host_evaluation_second()?)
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
    use serde_json::Value;
    use serde_json::json;
    use std::fs;

    #[test]
    fn archived_attestation_rejects_selection_overrides_before_workspace_access()
    -> Result<(), Box<dyn Error>> {
        let missing = tempfile::tempdir()?.path().join("missing");
        let digest = Sha256Digest::hash_content(b"fixture decision").to_string();
        for (options, expected) in [
            (&["--evidence", "arbitrary.json"][..], "--evidence"),
            (&["--policy", "consumer.critical_flow@1"][..], "--policy"),
            (
                &["--profile", "audience.default@1=region:us"][..],
                "--profile",
            ),
            (
                &["--scenario", "fixture.requirement#example=example@1"][..],
                "--scenario",
            ),
        ] {
            let args = ["attest", "--decision", digest.as_str()]
                .into_iter()
                .chain(options.iter().copied());
            let ParseOutcome::Run(parsed) = parse(args)? else {
                return Err("unexpected help".into());
            };
            let Err(error) = execute(parsed, &missing) else {
                return Err("archive accepted a selection override".into());
            };
            assert!(error.is::<ArchiveSelectionError>(), "{error}");
            let failure =
                crate::failure::execution_failure(crate::cli::CommandName::Attest, error.as_ref());
            assert_eq!(
                failure.error.code,
                eqm_protocol::CommandFailureCode::InvalidRequest
            );
            assert_eq!(failure.error.exit_code, crate::cli::USAGE_EXIT);
            assert!(failure.error.message.contains(expected));
        }
        assert!(parse(["attest", "--decision", &digest, "--baseline", &digest]).is_err());
        assert!(parse(["attest", "--decision", &digest, "--decision", &digest]).is_err());

        let ParseOutcome::Run(parsed) = parse(["attest", "--decision", "not-a-digest"])? else {
            return Err("unexpected help".into());
        };
        assert!(matches!(
            execute(parsed, &missing)
                .err()
                .as_deref()
                .and_then(|error| error.downcast_ref()),
            Some(ArchiveSelectionError::Digest)
        ));
        let ParseOutcome::Run(parsed) = parse([
            "attest",
            "--decision",
            "not-a-digest",
            "--signer",
            "fixture",
        ])?
        else {
            return Err("unexpected help".into());
        };
        let error = execute(parsed, &missing).err().ok_or("signing accepted")?;
        assert_eq!(
            error.to_string(),
            "no signer authority is configured for this workspace"
        );
        let ParseOutcome::Run(parsed) = parse([
            "attest",
            "--decision",
            digest.as_str(),
            "--signer",
            "fixture",
        ])?
        else {
            return Err("unexpected help".into());
        };
        let Err(error) = crate::commands::execute(parsed, &missing) else {
            return Err("the standalone dispatcher accepted signing".into());
        };
        assert_eq!(
            error.to_string(),
            "no signer authority is configured for this workspace"
        );
        Ok(())
    }

    #[test]
    fn result_digest_validation_rejects_tampering() -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let session_root = repository.path();
        let request = SessionRequest::new(Default::default(), crate::cli::CommandName::Attest);
        let session = prepare(&request, session_root)?;
        let path = session.repository_root().join("result.json");
        fs::write(&path, b"{}")?;
        let error = read_evidence(&session, &path, &mut 1)
            .err()
            .ok_or("attestation read beyond the aggregate budget")?;
        assert_eq!(
            error.to_string(),
            "evidence batch exceeds the aggregate byte limit"
        );
        assert!(read_evidence_set(&session, &[path]).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn evidence_discovery_distinguishes_absence_from_an_unsafe_directory()
    -> Result<(), Box<dyn Error>> {
        let repository = crate::test_support::example_repository()?;
        let request = SessionRequest::new(Default::default(), crate::cli::CommandName::Attest);
        let session = prepare(&request, repository.path())?;
        assert!(evidence_paths(&session, &BTreeSet::new())?.is_empty());
        let foreign = tempfile::tempdir()?;
        fs::create_dir(foreign.path().join("results"))?;
        std::os::unix::fs::symlink(foreign.path(), session.repository_root().join(".eqm"))?;
        let error = evidence_paths(&session, &BTreeSet::new())
            .err()
            .ok_or("symlinked discovery ancestor accepted")?;
        assert!(matches!(
            error.downcast_ref::<eqm_manifest::confined::ConfinedReadError>(),
            Some(eqm_manifest::confined::ConfinedReadError::Symlink)
        ));
        Ok(())
    }

    #[test]
    fn unsigned_statement_binds_exact_evidence_and_workspace() -> Result<(), Box<dyn Error>> {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/android-ios");
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::copy(source.join("eqm.toml"), root.join("eqm.toml"))?;
        fs::copy(source.join("eqm.lock"), root.join("eqm.lock"))?;
        copy_tree(&source.join("eqm"), &root.join("eqm"))?;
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
        let request = SessionRequest::new(Default::default(), crate::cli::CommandName::Attest);
        let session = prepare(&request, root)?;
        assert!(
            session
                .finalized()
                .graph()
                .waivers()
                .keys()
                .any(|(id, _)| id.as_str() == "waiver.android.signup_email")
        );
        let (scope, _) = evaluation::prepare_scope(&session, None, &[], &[])?;
        let profiles = serde_json::to_value(local_acquisition_profiles(scope.selection())?)?;
        let repository = repository_identity(root)?;
        let commit = git_output(root, &["rev-parse", "HEAD"])?;
        let digest = session.workspace_digest().to_string();
        let mut evidence = json!({
            "schema": eqm_protocol::EVIDENCE_RESULT_SCHEMA.to_string(),
            "subject": {
                "repository": repository,
                "repository_id_digest": Sha256Digest::hash_content(b"https://github.com/example/project").to_string(),
                "scope": {"kind":"target", "target":"android"},
                "source_commit": commit,
                "build_id": null,
                "artifact_digest": null,
                "target_configuration_digest": digest,
            },
            "target":"android",
            "unit":"account.create.signup.identifier",
            "requirements":["account.create.signup.identifier#email_default"],
            "facets":["release_presence"],
            "kind":"release_record",
            "evidence_spec_digest": Sha256Digest::hash_content(b"spec").to_string(),
            "contract_digest": session.workspace_digest().to_string(),
            "binding_digest": Sha256Digest::hash_content(b"binding").to_string(),
            "policy_digest": session.workspace_digest().to_string(),
            "runner_digest": null,
            "adapter_digest": null,
            "runtime_facts_digest": null,
            "release_record_digest": Sha256Digest::hash_content(b"release").to_string(),
            "profile_values": profiles,
            "producer":"producer://ci/fixture/v1",
            "claimed_trust":"trusted_ci",
            "observed_at":"2026-08-07T12:00:00Z",
            "payload":{"kind":"release_record","release_record_digest":Sha256Digest::hash_content(b"release").to_string()},
            "attachments":[]
        });
        let sealed = seal(&mut evidence)?;
        let result_root = root.join(".eqm/results");
        fs::create_dir_all(&result_root)?;
        fs::write(
            result_root.join(format!("{}.json", sealed.trim_start_matches("sha256:"))),
            serde_json::to_vec(&evidence)?,
        )?;
        let ParseOutcome::Run(parsed) = parse(["attest", "--format", "json", "--no-progress"])?
        else {
            return Err("unexpected help".into());
        };
        let execution = execute(parsed, root)?;
        assert_eq!(execution.exit_code, 0);
        assert_eq!(execution.payload.json["result"]["signed"], false);
        assert_eq!(
            execution.payload.json["result"]["statement"]["predicate"]["workspace_digest"],
            session.workspace_digest().to_string()
        );
        assert_eq!(
            execution.payload.json["result"]["statement"]["predicate"]["evidence_digests"][0],
            sealed
        );
        assert_eq!(
            execution.payload.json["result"]["statement"]["predicate"]["waivers"],
            json!([])
        );
        let ParseOutcome::Run(parsed) = parse(["attest", "--decision", &sealed])? else {
            return Err("unexpected help".into());
        };
        let Err(error) = execute(parsed, root) else {
            return Err("loose evidence satisfied an archive selector".into());
        };
        let failure =
            crate::failure::execution_failure(crate::cli::CommandName::Attest, error.as_ref());
        assert_eq!(failure.error.exit_code, 7);
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64")
        ))]
        assert_eq!(
            failure.error.code,
            eqm_protocol::CommandFailureCode::UnavailableWorkspace
        );
        Ok(())
    }

    fn seal(value: &mut Value) -> Result<String, Box<dyn Error>> {
        let digest =
            Sha256Digest::hash_content(&serde_json_canonicalizer::to_vec(value)?).to_string();
        let object = value.as_object_mut().ok_or("evidence object")?;
        object.insert("id".to_owned(), Value::String(digest.clone()));
        object.insert("result_digest".to_owned(), Value::String(digest.clone()));
        Ok(digest)
    }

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
